"""Parses and writes one large JSON document on many threads.

Arrays and objects are views of the parsed document, which stays in memory
as long as any view does. Other values are plain Python ones. `threads` is the
number of cores unless given, except in `for_each`. Integers beyond 64 bits are read as floats.

Invalid JSON raises ValueError.
"""

import os
from collections.abc import Callable, Iterator, Sequence
from typing import Any, final

type Value = None | bool | int | float | str | Array | Object

def parse(data: str | bytes, threads: int | None = None) -> Value: ...
def parse_file(path: str | os.PathLike[str], threads: int | None = None) -> Value: ...
def for_each(
    path: str | os.PathLike[str],
    path_to_list: Sequence[str],
    f: Callable[[Any], object],
    threads: int | None = None,
) -> int:
    """Calls `f` for each item of a list in a file that may not fit in memory.

    The path is the object keys that lead to the list. Items are plain Python
    values, in no particular order unless `threads` is 1, and `f` is called
    from several threads. Returns the number of items.

    `threads` is 2 unless given. More only helps if `f` spends its time without
    the GIL, and slows down small items.

    If `f` raises, it is not called again, but the exception only comes out
    once the rest of the file was read.
    """

def to_json(value: Any, threads: int | None = None) -> bytes:
    """Writes None, bool, int, float, str, list, tuple, dict, Array and Object.

    Only Array and Object are written on many threads: reading other Python
    values needs the GIL. Raises ValueError for infinities and NaN.
    """

@final
class Array:
    """Finding an element by index, and the first `len`, take linear time."""

    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[Value]: ...
    def __getitem__(self, index: int, /) -> Value: ...
    def columns(
        self, fields: Sequence[str | Sequence[str]], threads: int | None = None
    ) -> Table:
        """Takes fields out of a list of objects, on many threads.

        A field is a key, or the keys that lead to a nested value: the column
        for ["a", "b"] is named "a.b". Missing fields are null.

        A column holds booleans, integers, floats or text. Integers become
        floats, rounded beyond 2**53, if there are floats too, or both negative
        ones and ones above 2**63. Raises ValueError if a column has other
        mixtures, or arrays or objects.
        """

    def to_python(self) -> list[Any]: ...
    def to_json(self, threads: int | None = None) -> bytes: ...
    def write_file(self, path: str | os.PathLike[str], threads: int | None = None) -> None:
        """Replaces the file. Uses less memory than `to_json`."""

@final
class Table:
    """Columns in Arrow's format, which others can use without copying:
    `polars.DataFrame(table)`, `pyarrow.table(table)`. Does not keep the
    document in memory."""

    def __len__(self) -> int:
        """The number of rows."""

    def __arrow_c_stream__(self, requested_schema: object = None) -> object: ...
    def to_python(self) -> dict[str, list[Any]]:
        """A list per column. Not parallel."""

@final
class Object:
    """Finding a key, and the first `len`, take linear time.

    Duplicate keys are kept, and all are counted and iterated over, but
    looking one up gives the last. So does `to_python`.
    """

    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[str]: ...
    def __contains__(self, key: object, /) -> bool: ...
    def __getitem__(self, key: str, /) -> Value: ...
    def get(self, key: str, default: Any = None) -> Any: ...
    def keys(self) -> Iterator[str]: ...
    def values(self) -> Iterator[Value]: ...
    def items(self) -> Iterator[tuple[str, Value]]: ...
    def to_python(self) -> dict[str, Any]: ...
    def to_json(self, threads: int | None = None) -> bytes: ...
    def write_file(self, path: str | os.PathLike[str], threads: int | None = None) -> None:
        """Replaces the file. Uses less memory than `to_json`."""
