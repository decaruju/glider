# glider

A JSON parser in Rust that parses **one large document on many threads**, and
writes it back on many threads too. It has [Python bindings](#python). It is
meant for files of tens of megabytes and up, including files larger than RAM.
For small documents, or many documents at once, use
[simdjson](https://github.com/simdjson/simdjson) or
[sonic-rs](https://github.com/cloudwego/sonic-rs).

It is experimental: well tested, but not yet used in production.

## Usage

```rust,no_run
use std::path::Path;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
// Load and parse a file on 8 threads.
let doc = glider::parse_file(Path::new("events.json"), 8)?;
if let Some(glider::Value::Array(events)) = doc.root().get("results") {
    // Read it on 8 threads too.
    let counts = events.map_parts(8, |part| part.iter().count());
    println!("{} events", counts.iter().sum::<usize>());
}

// Go through a list in a file of any size, a few blocks at a time.
// Items come in no particular order.
let count = glider::for_each(Path::new("huge.json"), &["results"], 8, |event| {
    if let Some(glider::Value::String(id)) = event.get("id") {
        println!("{id}");
    }
})?;
println!("{count} events");

// Write a document, or any part of it, on 8 threads.
let json: String = doc.root().to_json(8);
glider::write_file(Path::new("copy.json"), doc.root(), 8)?;
# Ok(())
# }
```

`parse` and `parse_bytes` work on text in memory. `parse_file_mapped` is faster
than `parse_file`, but `unsafe`: nothing may change the file while the document
is in use.

Only parsed values can be written: there is no way yet to build a document, or
to write your own types. The output has no spaces. Numbers in it keep their
digits, unless they had an exponent or more than 19 digits.

### Python

```sh
cd python && maturin develop --release   # in a virtual environment
```

```python
import glider

doc = glider.parse_file("events.json")   # or parse(str or bytes)
print(len(doc["results"]), doc["results"][0]["id"])
doc["results"].write_file("results.json")
events = doc["results"].to_python()      # lists and dicts

glider.for_each("huge.json", ["results"], lambda event: print(event["id"]))
```

To get a few fields of every item, `columns` is much faster than a loop. It runs
on all cores, and the result goes to polars, pyarrow, pandas or DuckDB without
making a Python object per value:

```python
table = doc["results"].columns(["safetyreportid", ["patient", "patientsex"]])
frame = polars.DataFrame(table)          # or table.to_python(), for lists
```

From a file to a `polars.DataFrame`, on the M1 Pro:

| | City lots, 3 fields, 206,560 rows | openFDA, 4 fields, 12,000 rows |
|---|---|---|
| **glider**, `columns` | **43 ms** | **20 ms** |
| orjson, then a loop | 978 ms | 458 ms |

Arrays and objects are views of the parsed document. Parsing and writing them
runs on all cores, without the GIL. Turning them into lists and dicts does not:
`to_python` takes as long as `orjson.loads`, so it pays to do that only for the
parts you need. `glider.to_json` also takes ordinary Python values, but for
those `orjson` is about 3 times faster. See [glider.pyi](python/glider.pyi) for the rest.

## How it works

1. **Cut anywhere.** The text is split into equal blocks, without scanning it
   first. A block may start inside a string or not, so both are tried. The wrong
   one usually hits an impossible character within a few bytes. If both survive,
   counting quotes settles it. Each block then starts after its first comma
   outside a string.
2. **Parse blocks into partial trees, in parallel.** A block does not know what
   surrounds it. It records the containers it closes but did not open, the
   complete values in between, and the containers it opens but does not close:
   `tail } tail ] middle [ head { head`.
3. **Join them in order.** Each closing bracket is matched with the container
   that an earlier block left open, and only that container's entry is updated.
   This takes well under a millisecond, even for a 1 GB file.

What makes each block fast:

- **A bitmap index**, as in simdjson: SIMD finds quotes, brackets and other
  tokens 64 bytes at a time, but in pieces of 4 KB that stay in the cache. There
  are NEON, AVX2 and AVX-512 versions, chosen at run time on x86.
- **A flat tape** instead of a tree of allocations. Strings without escapes
  point into the text. Decimals keep their digits, and are converted when read.

**Writing** uses the same blocks. All but the first start just after a comma, so
each can be written alone, given which containers are open there. Strings that
had no escapes are copied from the text as they are.

If any block fails, the document is parsed again from start to end, so errors
are the same as those of an ordinary parser.

`for_each` uses the same blocks, but frees each one once its items were read.
All it keeps is which containers are still open, and an item that crosses
blocks. It cannot parse again, so errors are found as it goes: some items will
have been handled before one is reported.

## Results

Time to load, parse and read every value of a cached file, on all cores:

| | M1 Pro, 190 MB | M1 Pro, 1.08 GB | Xeon 8488C, 190 MB | Xeon 8488C, 1.08 GB |
|---|---|---|---|---|
| **glider**, mapped file | **56 ms** | **148 ms** | **82 ms** | **172 ms** |
| glider, normal loading | 59 ms | 163 ms | 95 ms | 238 ms |
| simdjson 5.5 (C++) | 256 ms | 673 ms | 315 ms | 838 ms |
| [sebishogun/simdjson](https://github.com/sebishogun/simdjson) (Go) | 314 ms | 822 ms | 351 ms | 897 ms |

The M1 Pro has 10 cores, and the Xeon 4 cores with 8 threads. The files are San
Francisco's city lots, mostly numbers, and openFDA reports, mostly text.

- simdjson parses on one thread. It was given parallel loading and reading, and
  on Linux, huge pages would make it faster.
- The Go library does better if the root of the document is a list, and was
  given a way to read in parallel.
- **On one thread, simdjson is faster**: 1.2 to 1.7 times on the Xeon.
- A 20 GB file on a Mac with 16 GB of RAM took 5 to 6 seconds with `for_each`,
  in less than 1 GB of memory.
- Not tested on more than 10 cores.

Time to write a parsed document to memory, and free the text, on the M1 Pro:

| | City lots, 190 MB | openFDA, 211 MB |
|---|---|---|
| **glider**, 10 threads | **27 ms** | **17 ms** |
| glider, 1 thread | 192 ms | 72 ms |
| simdjson 5.5 (C++) | 143 ms | 59 ms |
| sonic-rs | 230 ms | 72 ms |
| serde_json | 277 ms | 118 ms |

The others write on one thread, and there simdjson is the fastest.

## Limits

- Nesting is limited to 512 levels.
- Object lookups are linear, and the last of duplicate keys wins.
- `parse_file`, `parse_file_mapped` and `for_each` need a Unix system.
- `for_each` reads one list per pass, and each item has to fit in memory.

## Development

`nix develop` opens a shell with the right version of Rust.

```sh
cargo test --release
# The x86 code, on a Mac:
ROSETTA_ADVERTISE_AVX=1 cargo test --target x86_64-apple-darwin

# Benchmarks. The first line downloads several hundred MB.
bench/fetch.sh
cd bench && cargo run --release
cargo run --release -- --write ../data/citylots.json ../data/fda_events.json

# Python, in a virtual environment:
cd ../python && maturin develop --release && python tests/test_glider.py
```

## License

[MIT](LICENSE)
