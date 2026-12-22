"""Builds a 20 GB document with two lists deep inside: make_mixed.py DATA_FOLDER OUTPUT

Needs citylots_array.json and fda_1gb_array.json, the lists of those files."""
import sys

folder, output = sys.argv[1], sys.argv[2]
MAPS, EVENTS = 53, 9


def inside(name):
    """The items of a list, without its brackets."""
    with open(f"{folder}/{name}", "rb") as file:
        data = file.read()
    return memoryview(data)[data.index(b"[") + 1 : data.rindex(b"]")]


with open(output, "wb") as out:
    out.write(b"""{
  "meta": {
    "events": [1, 2, 3],
    "data": {"events": ["not this one"], "map": {"features": [null]}},
    "note": "\\"data\\": {\\"events\\": [\\"nor this\\"]}"
  },
  "data": {
    "features": [{"not": "here"}],
    "map": {
      "type": "FeatureCollection",
      "features": [""")
    items = inside("citylots_array.json")
    for i in range(MAPS):
        if i == MAPS // 2:
            out.write(b'{"type":"Feature","giant":[')
            out.write(items)
            out.write(b"]},")
        out.write(items)
        out.write(b"," if i < MAPS - 1 else b"]\n    },\n    \"events\": [")
    items = inside("fda_1gb_array.json")
    for i in range(EVENTS):
        out.write(items)
        out.write(b"," if i < EVENTS - 1 else b"]\n  },\n")
    out.write(b'  "events": [],\n  "end": true\n}\n')
