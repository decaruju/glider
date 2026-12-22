import enum
import gc
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path

import glider

try:
    import pyarrow
except ImportError:
    pyarrow = None  # Then only `to_python` is checked.

TEXT = '{"a":[1,-2.50,"é \\"q\\"",null,true,18446744073709551615],"b":{"c":[],"d":{}},"a":[7,[8]]}'
BIG = '{"list":[' + ",".join(f'{{"id":{i},"s":"é\\n{i}","x":[{i}.5,null]}}' for i in range(50_000)) + "]}"


class Test(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "test.json"

    def test_matches_json(self):
        self.path.write_text(BIG, encoding="utf-8")
        for value in glider.parse(BIG), glider.parse(BIG.encode()), glider.parse_file(self.path):
            self.assertEqual(value.to_python(), json.loads(BIG))
            self.assertEqual(value.to_json(), BIG.encode())
            self.assertEqual(value.to_json(threads=1), BIG.encode())
        self.assertEqual(glider.parse_file(str(self.path), threads=2)["list"][-1]["id"], 49_999)
        for text in "null", "true", "1", "-1.5", '"é"', "18446744073709551615":
            value = glider.parse(text)
            self.assertEqual(value, json.loads(text))
            self.assertIs(type(value), type(json.loads(text)))

    def test_views(self):
        value = glider.parse(TEXT)
        self.assertIsInstance(value, glider.Object)
        self.assertEqual(len(value), 3)
        self.assertEqual(list(value), ["a", "b", "a"])
        self.assertEqual(list(value.keys()), ["a", "b", "a"])
        self.assertEqual([k for k, _ in value.items()], ["a", "b", "a"])
        self.assertEqual(len(list(value.values())), 3)
        self.assertEqual(value.to_python(), json.loads(TEXT))
        self.assertEqual(value.to_json(), TEXT.encode())
        # The last duplicate wins.
        self.assertEqual(value["a"].to_python(), [7, [8]])
        first = next(value.values())
        self.assertEqual(list(first), [1, -2.5, 'é "q"', None, True, 2**64 - 1])
        self.assertEqual((first[0], first[-1], first[-6]), (1, 2**64 - 1, 1))
        for index in 6, -7:
            with self.assertRaises(IndexError):
                first[index]
        self.assertTrue("a" in value and "z" not in value and 1 not in value)
        self.assertIsNone(value.get("z"))
        self.assertEqual(value.get("z", 5), 5)
        with self.assertRaises(KeyError):
            value["z"]
        self.assertEqual((len(value["b"]["c"]), len(value["b"]["d"])), (0, 0))

    def test_views_keep_the_document(self):
        def make():
            text = "".join(["[[", "1," * 100_000, '"end"]]'])
            return iter(glider.parse(text)[0]), glider.parse(text.encode())[0]

        items, view = make()
        gc.collect()
        junk = [b"x" * 200_000 for _ in range(50)]
        self.assertEqual(list(items)[-1], "end")
        self.assertEqual(view[-1], "end")
        del junk

    def columns(self, items, fields, threads=None):
        """Checks every way to read a table, with several numbers of blocks."""
        text = json.dumps(items)
        table = glider.parse(text, threads).columns(fields, threads)
        expected = {}
        for field in fields:
            path = [field] if isinstance(field, str) else field
            column = expected[".".join(path)] = []
            for value in items:
                for key in path:
                    value = value.get(key) if isinstance(value, dict) else None
                column.append(value)
        self.assertEqual(len(table), len(items))
        self.assertEqual(table.to_python(), expected)
        if pyarrow:
            arrow = pyarrow.table(table)
            arrow.validate(full=True)
            self.assertEqual(arrow.to_pydict(), expected)
            del table
            gc.collect()
            column = arrow.column(0)
            del arrow
            self.assertEqual(column.to_pylist(), next(iter(expected.values())))
            return pyarrow.table({"x": column}).schema.field("x").type

    def test_columns(self):
        fields = ["id", ["in", "x"], ["in", "deep", "s"], "b", "none", "late", "f"]
        items = [
            {
                "id": i,
                "in": {"x": i / 4, "skip": [1, {"x": 2}], "deep": {"s": f"é{i}" * (i % 4)}},
                "b": i % 3 == 0 if i % 5 else None,
                "f": i if i % 1000 else i + 0.5,
                **({"late": -i} if i > 40_000 else {}),
            }
            for i in range(60_000)
        ]
        items[7] = 7
        items[8] = {}
        items[9]["in"] = None
        for threads in None, 1:
            self.columns(items, fields, threads)
        for n in 0, 1, 8, 9:
            self.columns(items[:n], fields)

    def test_column_types(self):
        big = 2**64 - 1
        for values, kind in (
            ([1, None, -2], "int64"),
            ([1, big], "uint64"),
            ([big, None, 1], "uint64"),
            ([1, 2.5], "double"),
            ([-1, 2.5, 2**63], "double"),
            ([-1, 2**63, 2.5], "double"),
            ([2**63, None, -1], "double"),
            ([-1, 2**63], "double"),
            ([None, True], "bool"),
            (["", None, "a\nb"], "large_string"),
            ([None, None], "null"),
        ):
            with self.subTest(values):
                got = self.columns([{"a": v} for v in values], ["a"])
                self.assertIn(str(got), (kind, "None"))
        for values in [1, "a"], ["a", 1], [True, 1], [1, []], [{}]:
            with self.subTest(values), self.assertRaisesRegex(ValueError, '"a"'):
                glider.parse(json.dumps([{"a": v} for v in values])).columns(["a"])
        # A type that only shows up in another block.
        items = [{"a": i} for i in range(100_000)]
        for first, last, error in (0, "x", True), (0, 0.5, False), (0, big, False), (-1, 2**63, False):
            array = glider.parse(json.dumps([{"a": first}, *items, {"a": last}]))
            if error:
                self.assertRaises(ValueError, array.columns, ["a"])
            else:
                self.assertEqual(array.columns(["a"]).to_python()["a"][-2:], [99_999, last])
        # The last duplicate wins, whole.
        array = glider.parse('[{"a":{"x":1,"y":2},"a":{"y":3}}]')
        table = array.columns([["a", "x"], ["a", "y"]])
        self.assertEqual(table.to_python(), {"a.x": [None], "a.y": [3]})
        for fields in ["a", "a"], [[]], ["a\0"], ["a.b", ["a", "b"]]:
            self.assertRaises(ValueError, array.columns, fields)

    def test_unused_stream(self):
        table = glider.parse('[{"a":1}]').columns(["a"])
        for _ in range(1000):
            table.__arrow_c_stream__()

    def test_errors(self):
        self.path.write_text("[1,}")
        for call in (
            lambda: glider.parse("[1,}"),
            lambda: glider.parse(b'["\xff"]'),
            lambda: glider.parse_file(self.path),
            lambda: glider.for_each(self.path, [], lambda _: None),
        ):
            self.assertRaises(ValueError, call)
        self.assertRaises(TypeError, glider.parse, bytearray(b"[]"))
        missing = self.path.parent / "none" / "file"
        self.assertRaises(FileNotFoundError, glider.parse_file, missing)
        self.assertRaises(FileNotFoundError, glider.parse("[]").write_file, missing)

    def test_for_each(self):
        self.path.write_text(BIG, encoding="utf-8")
        seen, lock = [], threading.Lock()

        def add(item):
            with lock:
                seen.append(item)

        self.assertEqual(glider.for_each(self.path, ["list"], add), 50_000)
        self.assertEqual(sorted(seen, key=lambda item: item["id"]), json.loads(BIG)["list"])
        seen.clear()
        glider.for_each(self.path, ["list"], add, threads=1)
        self.assertEqual(seen, json.loads(BIG)["list"])

        calls = []

        def fail(item):
            calls.append(item)
            raise KeyError("mine")

        with self.assertRaisesRegex(KeyError, "mine"):
            glider.for_each(self.path, ["list"], fail)
        self.assertLessEqual(len(calls), os.cpu_count())
        with self.assertRaises(ValueError):
            glider.for_each(self.path, ["none"], add)

    def test_write_file(self):
        glider.parse(BIG).write_file(self.path)
        self.assertEqual(self.path.read_bytes(), BIG.encode())
        glider.parse("[]").write_file(str(self.path), threads=1)
        self.assertEqual(self.path.read_bytes(), b"[]")

    def test_to_json(self):
        class Color(enum.IntEnum):
            RED = 3

        value = {"a": [1, 2**70, -1.5, 1e300, "é\0\"\\\n", None, True, (), {}], "c": Color.RED}
        self.assertEqual(json.loads(glider.to_json(value)), json.loads(json.dumps(value)))
        view = glider.parse(TEXT)
        self.assertEqual(glider.to_json(view), TEXT.encode())
        self.assertEqual(glider.to_json([view, 1]), b"[" + TEXT.encode() + b",1]")
        self.assertEqual(glider.to_json("x"), b'"x"')
        circular = []
        circular.append(circular)
        for bad in float("nan"), float("inf"), circular:
            self.assertRaises(ValueError, glider.to_json, bad)
        for bad in {1: 2}, {1, 2}, object(), b"x":
            self.assertRaises(TypeError, glider.to_json, bad)


if __name__ == "__main__":
    unittest.main()
