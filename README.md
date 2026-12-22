# glider

A JSON parser in Rust that parses **one large document on many threads**. It is
meant for files of tens of megabytes and up, including files larger than RAM.
For small documents, or many documents at once, use
[simdjson](https://github.com/simdjson/simdjson) or
[sonic-rs](https://github.com/cloudwego/sonic-rs).

It is experimental: well tested, but not yet used in production.

## Usage

```rust,no_run
use std::path::Path;

# fn main() -> Result<(), glider::FileError> {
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
# Ok(())
# }
```

`parse` and `parse_bytes` work on text in memory. `parse_file_mapped` is faster
than `parse_file`, but `unsafe`: nothing may change the file while the document
is in use.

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
```

## License

[MIT](LICENSE)
