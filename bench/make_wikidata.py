"""Builds a big file like a Wikidata dump: make_wikidata.py HEAD_GZ OUTPUT BYTES

HEAD_GZ is the start of latest-all.json.gz, which can end anywhere. Its complete
entities, one per line, are repeated until OUTPUT has about BYTES bytes."""
import sys
import zlib

source, output, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])


def entities():
    """Yields pieces of whole lines, each line ending in a comma."""
    inflate = zlib.decompressobj(wbits=31)
    rest = b""
    first = True
    with open(source, "rb") as file:
        while piece := file.read(1 << 22):
            while piece:
                rest += inflate.decompress(piece)
                piece = inflate.unused_data
                if inflate.eof:  # The dump is many gzip members in a row.
                    inflate = zlib.decompressobj(wbits=31)
            if first:
                assert rest.startswith(b"[\n"), rest[:20]
                rest, first = rest[2:], False
            cut = rest.rfind(b",\n") + 2
            if cut > 1:
                yield rest[:cut]
                rest = rest[cut:]


size = count = 0
last = b""
with open(output, "wb") as out:
    out.write(b"[\n")
    for piece in entities():
        size += out.write(piece)
        count += piece.count(b",\n")
once = size
with open(output, "r+b") as out, open(output, "rb") as copy:
    out.seek(2 + size)
    copy.seek(2)
    while size < limit:
        piece = copy.read(min(1 << 24, limit - size))
        if size + len(piece) >= limit:
            piece = piece[: piece.rfind(b",\n") + 2]
            size += out.write(piece)
            break
        size += out.write(piece)
        out.flush()
    out.seek(size)  # Replaces the last comma, 2 bytes from the end.
    out.truncate()
    out.write(b"\n]\n")
print(f"{count} entities in {once} bytes, repeated {size / once:.2f} times")
