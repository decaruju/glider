//! cargo run --release [-- FILE...]
//!
//! Every parser starts from the same bytes and must check UTF-8. Each runs in
//! its own process, in several rounds, so that heat and load hit all alike.
//! `parse` ends with a tree; `total` also reads every value and frees it.

use std::hint::black_box;
use std::process::Command;
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

const PARSERS: &[&str] = &[
    "glider-1",
    "glider-10",
    "glider-10-par",
    "sonic-rs",
    "flexon",
    #[cfg(not(all(target_arch = "x86_64", target_vendor = "apple")))]
    "asmjson",
    "simd-json",
    "jiter",
    "serde_json",
    "simdjson-dom-new",
];
const ROUNDS: usize = 3;
const BUDGET: Duration = Duration::from_millis(150);
const MIN_RUNS: usize = 3;

/// A digest that does not depend on the order of members.
#[repr(C)]
#[derive(Default, Clone, Copy, PartialEq, Debug)]
struct Sum {
    nodes: u64,
    text: u64,
    numbers: u64,
}

impl Sum {
    fn text(&mut self, s: &str) {
        self.text += s.len() as u64;
    }
    fn number(&mut self, n: f64) {
        self.numbers = self.numbers.wrapping_add(n.to_bits());
    }
}

#[repr(C)]
#[derive(Default)]
struct Sample {
    parse: f64,
    total: f64,
    sum: Sum,
}

unsafe extern "C" {
    fn simdjson_dom(
        buf: *const u8,
        len: usize,
        reuse: bool,
        readers: u32,
        out: *mut Sample,
    ) -> bool;
    fn simdjson_ondemand(buf: *const u8, len: usize, out: *mut Sample) -> bool;
    /// Parses, then times writing the document. `write` gets the text.
    fn simdjson_write(
        buf: *const u8,
        len: usize,
        runs: usize,
        seconds: *mut f64,
        write: extern "C" fn(*const u8, usize),
    ) -> bool;
    fn simdjson_padding() -> usize;
    fn simdjson_kernel() -> *const std::ffi::c_char;
}

fn walk_glider(v: glider::Value, s: &mut Sum) {
    use glider::Value as V;
    s.nodes += 1;
    match v {
        V::Null | V::Bool(_) => {}
        V::Int(n) => s.number(n as f64),
        V::UInt(n) => s.number(n as f64),
        V::Float(n) => s.number(n),
        V::String(t) => s.text(t),
        V::Array(a) => a.iter().for_each(|v| walk_glider(v, s)),
        V::Object(o) => o.iter().for_each(|(k, v)| {
            s.text(k);
            walk_glider(v, s)
        }),
    }
}

/// Reads containers that span blocks with several threads. Goes into the root's
/// members, since the long array is usually in one of them.
fn walk_glider_parallel(v: glider::Value, threads: usize, s: &mut Sum) {
    use glider::Value as V;
    let sums = match v {
        V::Array(a) if a.parts().nth(1).is_some() => a.map_parts(threads, |part| {
            let mut sum = Sum::default();
            part.iter().for_each(|v| walk_glider(v, &mut sum));
            sum
        }),
        V::Object(o) => {
            for (k, v) in o.iter() {
                s.text(k);
                walk_glider_parallel(v, threads, s);
            }
            Vec::new()
        }
        _ => return walk_glider(v, s),
    };
    s.nodes += 1;
    for sum in sums {
        s.nodes += sum.nodes;
        s.text += sum.text;
        s.numbers = s.numbers.wrapping_add(sum.numbers);
    }
}

fn walk_serde(v: &serde_json::Value, s: &mut Sum) {
    use serde_json::Value as V;
    s.nodes += 1;
    match v {
        V::Null | V::Bool(_) => {}
        V::Number(n) => s.number(n.as_f64().unwrap()),
        V::String(t) => s.text(t),
        V::Array(a) => a.iter().for_each(|v| walk_serde(v, s)),
        V::Object(o) => o.iter().for_each(|(k, v)| {
            s.text(k);
            walk_serde(v, s)
        }),
    }
}

fn walk_simd(v: &simd_json::BorrowedValue, s: &mut Sum) {
    use simd_json::{BorrowedValue as V, StaticNode as N};
    s.nodes += 1;
    match v {
        V::Static(N::I64(n)) => s.number(*n as f64),
        V::Static(N::U64(n)) => s.number(*n as f64),
        V::Static(N::F64(n)) => s.number(*n),
        V::Static(_) => {}
        V::String(t) => s.text(t),
        V::Array(a) => a.iter().for_each(|v| walk_simd(v, s)),
        V::Object(o) => o.iter().for_each(|(k, v)| {
            s.text(k);
            walk_simd(v, s)
        }),
    }
}

fn walk_sonic(v: &sonic_rs::Value, s: &mut Sum) {
    use sonic_rs::{JsonNumberTrait, ValueRef as V};
    s.nodes += 1;
    match v.as_ref() {
        V::Null | V::Bool(_) => {}
        V::Number(n) => s.number(n.as_f64().unwrap()),
        V::String(t) => s.text(t),
        V::Array(a) => a.iter().for_each(|v| walk_sonic(v, s)),
        V::Object(o) => o.iter().for_each(|(k, v)| {
            s.text(k);
            walk_sonic(v, s)
        }),
    }
}

fn walk_flexon(v: &flexon::Value, s: &mut Sum) {
    s.nodes += 1;
    if let Some(t) = v.as_str() {
        s.text(t);
    } else if let Some(n) = v.as_f64() {
        s.number(n);
    } else if let Some(n) = v.as_i64() {
        s.number(n as f64);
    } else if let Some(n) = v.as_u64() {
        s.number(n as f64);
    } else if let Some(a) = v.as_array() {
        a.iter().for_each(|v| walk_flexon(v, s));
    } else if let Some(o) = v.as_object() {
        o.as_slice().iter().for_each(|(k, v)| {
            s.text(k.as_str());
            walk_flexon(v, s)
        });
    }
}

/// It keeps numbers as text, so reading them includes parsing them.
#[cfg(not(all(target_arch = "x86_64", target_vendor = "apple")))]
fn walk_asmjson(v: asmjson::DomRef, s: &mut Sum) {
    use asmjson::JsonRef;
    s.nodes += 1;
    if let Some(t) = v.as_str() {
        s.text(t);
    } else if let Some(n) = v.as_f64() {
        s.number(n);
    } else if let Some(items) = v.array_iter() {
        items.for_each(|v| walk_asmjson(v, s));
    } else if let Some(members) = v.object_iter() {
        members.for_each(|(k, v)| {
            s.text(k);
            walk_asmjson(v, s)
        });
    }
}

fn walk_jiter(v: &jiter::JsonValue, s: &mut Sum) {
    use jiter::JsonValue as V;
    s.nodes += 1;
    match v {
        V::Int(n) => s.number(*n as f64),
        V::Float(n) => s.number(*n),
        V::Str(t) => s.text(t),
        V::Array(a) => a.iter().for_each(|v| walk_jiter(v, s)),
        V::Object(o) => o.iter().for_each(|(k, v)| {
            s.text(k);
            walk_jiter(v, s)
        }),
        _ => {}
    }
}

fn time<T>(parse: impl FnOnce() -> T, walk: impl FnOnce(&T, &mut Sum)) -> Sample {
    let mut sum = Sum::default();
    let start = Instant::now();
    let tree = black_box(parse());
    let parsed = start.elapsed();
    walk(&tree, &mut sum);
    drop(tree);
    Sample {
        parse: parsed.as_secs_f64(),
        total: start.elapsed().as_secs_f64(),
        sum,
    }
}

/// `padded` has the spare bytes that simdjson wants after the first `len`.
fn run_once(parser: &str, padded: &[u8], len: usize) -> Sample {
    let bytes = &padded[..len];
    let mut sample = Sample::default();
    // SAFETY: `padded` is longer than `len` by the padding simdjson asks for.
    let cpp = |ok: bool| assert!(ok, "simdjson failed");
    match parser {
        "simdjson-dom-reused" => {
            cpp(unsafe { simdjson_dom(padded.as_ptr(), len, true, 1, &mut sample) })
        }
        "simdjson-dom-new" => {
            cpp(unsafe { simdjson_dom(padded.as_ptr(), len, false, 1, &mut sample) })
        }
        "simdjson-dom-par" => {
            cpp(unsafe { simdjson_dom(padded.as_ptr(), len, false, 10, &mut sample) })
        }
        "simdjson-ondemand" => cpp(unsafe { simdjson_ondemand(padded.as_ptr(), len, &mut sample) }),
        "sonic-rs" => {
            return time(
                || sonic_rs::from_slice::<sonic_rs::Value>(bytes).unwrap(),
                walk_sonic,
            );
        }
        "flexon" => {
            return time(
                || {
                    flexon::Parser::from_slice(bytes)
                        .parse::<flexon::Value>()
                        .unwrap()
                },
                walk_flexon,
            );
        }
        "jiter" => {
            return time(
                || jiter::JsonValue::parse(bytes, false).unwrap(),
                walk_jiter,
            );
        }
        #[cfg(not(all(target_arch = "x86_64", target_vendor = "apple")))]
        "asmjson" => {
            return time(
                || asmjson::parse_to_dom(std::str::from_utf8(bytes).unwrap(), None).unwrap(),
                |dom, s| walk_asmjson(dom.root().unwrap(), s),
            );
        }
        "serde_json" => return time(|| serde_json::from_slice(bytes).unwrap(), walk_serde),
        "simd-json" => {
            // It overwrites its input, so the copy is part of its cost.
            let mut sum = Sum::default();
            let start = Instant::now();
            let mut copy = bytes.to_vec();
            let tree = black_box(simd_json::to_borrowed_value(&mut copy).unwrap());
            let parse = start.elapsed().as_secs_f64();
            walk_simd(&tree, &mut sum);
            drop(tree);
            drop(copy);
            return Sample {
                parse,
                total: start.elapsed().as_secs_f64(),
                sum,
            };
        }
        _ => {
            if let Some(threads) = parser
                .strip_prefix("glider-")
                .and_then(|p| p.strip_suffix("-par"))
            {
                let threads = threads.parse().unwrap();
                return time(
                    || glider::parse_bytes_with_threads(bytes, threads).unwrap(),
                    |doc, s| walk_glider_parallel(doc.root(), threads, s),
                );
            }
            let threads = parser
                .strip_prefix("glider-")
                .expect("a known parser")
                .parse()
                .unwrap();
            return time(
                || glider::parse_bytes_with_threads(bytes, threads).unwrap(),
                |doc, s| walk_glider(doc.root(), s),
            );
        }
    }
    sample
}

/// Prints the digest, the peak memory, then one line per run.
fn child(parser: &str, file: &str) {
    let mut padded = std::fs::read(file).unwrap();
    let len = padded.len();
    padded.resize(len + unsafe { simdjson_padding() }, b' ');
    let sum = run_once(parser, &padded, len).sum; // Also warms up.
    println!("{} {} {}", sum.nodes, sum.text, sum.numbers);
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    println!("{}", usage.ru_maxrss as usize * unit);
    let start = Instant::now();
    let mut runs = 0;
    while runs < MIN_RUNS || start.elapsed() < BUDGET {
        let sample = run_once(parser, &padded, len);
        assert_eq!(sample.sum, sum);
        println!("{} {}", sample.parse, sample.total);
        runs += 1;
    }
}

/// Parses once in a fresh process, as a real program would. Parser `none` only
/// reads the file. Prints parse, total, and CPU time of the whole process.
fn once(parser: &str, file: &str) {
    let mut padded = std::fs::read(file).unwrap();
    let len = padded.len();
    padded.resize(len + unsafe { simdjson_padding() }, b' ');
    let sample = if parser == "none" {
        Sample::default()
    } else {
        run_once(parser, &padded, len)
    };
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    println!(
        "{} {} {}",
        sample.parse,
        sample.total,
        seconds(usage.ru_utime) + seconds(usage.ru_stime)
    );
}

/// Loads the file with 10 threads, for parsers that cannot do it themselves.
fn load_parallel(file: &str, spare: usize) -> (Vec<u8>, usize) {
    use std::os::unix::fs::FileExt;
    let file = std::fs::File::open(file).unwrap();
    let len = file.metadata().unwrap().len() as usize;
    let mut bytes = vec![0; len + spare];
    let part = len.div_ceil(10);
    std::thread::scope(|scope| {
        for (i, chunk) in bytes[..len].chunks_mut(part).enumerate() {
            let file = &file;
            scope.spawn(move || file.read_exact_at(chunk, (i * part) as u64).unwrap());
        }
    });
    (bytes, len)
}

fn load(file: &str, spare: usize) -> (Vec<u8>, usize) {
    use std::io::Read;
    let mut file = std::fs::File::open(file).unwrap();
    let len = file.metadata().unwrap().len() as usize;
    let mut bytes = Vec::with_capacity(len + spare + 1);
    file.read_to_end(&mut bytes).unwrap();
    bytes.resize(len + spare, b' ');
    (bytes, len)
}

/// The whole job, once: from a path, to every value read and all memory freed.
/// Prints the time until there is a tree, the total, and the digest.
fn whole(how: &str, file: &str) {
    let padding = unsafe { simdjson_padding() };
    let start = Instant::now();
    let (ready, sum) = match how {
        "glider-file" | "glider-file-par" | "glider-mapped-par" => {
            let doc = match how {
                // SAFETY: nothing changes the test files.
                "glider-mapped-par" => unsafe { glider::parse_file_mapped(file.as_ref(), 10) },
                _ => glider::parse_file(file.as_ref(), 10),
            }
            .unwrap();
            let ready = start.elapsed();
            let mut sum = Sum::default();
            match how {
                "glider-file" => walk_glider(doc.root(), &mut sum),
                _ => walk_glider_parallel(doc.root(), 10, &mut sum),
            }
            (ready.as_secs_f64(), sum)
        }
        _ => {
            let (parser, loader) = how.rsplit_once('/').expect("parser/loader");
            let (bytes, len) = match loader {
                "serial" => load(file, padding),
                _ => load_parallel(file, padding),
            };
            let loaded = start.elapsed().as_secs_f64();
            let sample = run_once(parser, &bytes, len);
            (loaded + sample.parse, sample.sum)
        }
    };
    println!(
        "{ready} {} {} {} {}",
        start.elapsed().as_secs_f64(),
        sum.nodes,
        sum.text,
        sum.numbers
    );
}

/// Many documents at once: every core parses, reads and frees its own copy.
/// The other way to use all cores is one document at a time on all of them.
fn many(file: &str) {
    const COPIES: usize = 10;
    let mut padded = std::fs::read(file).unwrap();
    let len = padded.len();
    padded.resize(len + unsafe { simdjson_padding() }, b' ');
    let modes = [
        ("simdjson-dom-new", true),
        ("glider-1", true),
        ("sonic-rs", true),
        ("flexon", true),
        ("simd-json", true),
        ("serde_json", true),
        ("glider-10-par", false),
    ];
    let mut speeds = [const { Vec::new() }; 7];
    for round in 0..6 {
        for (i, (parser, together)) in modes.into_iter().enumerate() {
            const REPEAT: usize = 3;
            let copies = vec![padded.clone(); COPIES];
            let start = Instant::now();
            if together {
                std::thread::scope(|scope| {
                    for copy in &copies {
                        scope.spawn(move || {
                            (0..REPEAT).for_each(|_| drop(black_box(run_once(parser, copy, len))))
                        });
                    }
                });
            } else {
                (0..REPEAT * COPIES).for_each(|_| drop(black_box(run_once(parser, &padded, len))));
            }
            if round > 0 {
                speeds[i]
                    .push((len * REPEAT * COPIES) as f64 / start.elapsed().as_secs_f64() / 1e9);
            }
        }
    }
    for ((parser, together), mut speeds) in modes.into_iter().zip(speeds) {
        speeds.sort_by(f64::total_cmp);
        let how = if together {
            "10 documents at once"
        } else {
            "one document at a time"
        };
        println!(
            "{parser:<18} {how:<24} {:>6.2} GB/s",
            speeds[speeds.len() / 2]
        );
    }
}

/// Compares every key, string and number with serde_json, exactly.
fn same(ours: glider::Value, theirs: &serde_json::Value) -> bool {
    use glider::Value as V;
    use serde_json::Value as S;
    match (ours, theirs) {
        (V::Null, S::Null) => true,
        (V::Bool(a), S::Bool(b)) => a == *b,
        (V::Int(a), S::Number(b)) => b.as_i64() == Some(a),
        (V::UInt(a), S::Number(b)) => b.as_u64() == Some(a),
        (V::Float(a), S::Number(b)) => b.is_f64() && b.as_f64().unwrap().to_bits() == a.to_bits(),
        (V::String(a), S::String(b)) => a == b,
        (V::Array(a), S::Array(b)) => {
            a.iter().count() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (V::Object(a), S::Object(b)) => {
            a.iter().count() == b.len()
                && a.iter().all(|(k, v)| b.get(k).is_some_and(|b| same(v, b)))
        }
        _ => false,
    }
}

fn verify(file: &str) {
    let mut bytes = std::fs::read(file).unwrap();
    let theirs: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let ours = glider::parse_bytes(&bytes).unwrap();
    println!(
        "identical to serde_json: {} ({} blocks)",
        same(ours.root(), &theirs),
        ours.block_count()
    );
    let from_file = glider::parse_file(file.as_ref(), 10).unwrap();
    println!(
        "parse_file identical: {} ({} blocks)",
        same(from_file.root(), &theirs),
        from_file.block_count()
    );
    drop((ours, theirs, from_file));
    let (mut agree, mut rejected) = (0, 0);
    let damage = *b"\"],}x\\:0\xFF";
    for (i, byte) in damage.into_iter().enumerate() {
        let at = bytes.len() / 10 * (i + 1) + i * 7;
        let old = std::mem::replace(&mut bytes[at], byte);
        let ours = glider::parse_bytes(&bytes);
        let theirs = serde_json::from_slice::<serde_json::Value>(&bytes);
        rejected += theirs.is_err() as usize;
        agree += match (&ours, &theirs) {
            (Ok(a), Ok(b)) => same(a.root(), b),
            (Err(_), Err(_)) => true,
            _ => false,
        } as usize;
        bytes[at] = old;
    }
    println!(
        "damaged copies: agree with serde_json on {agree} of {}, {rejected} of them invalid",
        damage.len()
    );
}

/// Prints a digest of what a parser wrote.
fn print_written(json: &[u8]) {
    let mut sum = Sum::default();
    walk_glider(glider::parse_bytes(json).unwrap().root(), &mut sum);
    print!("{:>8.1} MB, digest {:?}", json.len() as f64 / 1e6, sum);
}

/// Times writing a document that is already parsed, and freeing the text.
/// The first run is not counted. Each parser writes what it parsed itself.
fn write(file: &str) {
    const RUNS: usize = 9;
    let mut padded = std::fs::read(file).unwrap();
    let len = padded.len();
    padded.resize(len + unsafe { simdjson_padding() }, b' ');
    let bytes = &padded[..len];
    println!("\n{}", file.rsplit('/').next().unwrap());

    fn report(name: &str, write: impl Fn() -> Vec<u8>) {
        print!("{name:<16}");
        print_written(&write());
        let times = (0..RUNS).map(|_| {
            let start = Instant::now();
            drop(black_box(write()));
            start.elapsed().as_secs_f64()
        });
        let [lo, mid, hi] = spread(times.collect());
        println!("  {mid:>8.2} ms ({lo:.2}-{hi:.2})");
    }
    {
        let doc = glider::parse_bytes(bytes).unwrap();
        for threads in [1, 10] {
            let write = || doc.root().to_json(threads).into_bytes();
            report(&format!("glider-{threads}"), write);
        }
        let path = std::env::temp_dir().join(format!("glider-bench-{}", std::process::id()));
        let to_file = |write: &dyn Fn()| {
            let times = (0..RUNS).map(|_| {
                let _ = std::fs::remove_file(&path);
                let start = Instant::now();
                write();
                start.elapsed().as_secs_f64()
            });
            let [lo, mid, hi] = spread(times.collect());
            println!("  {mid:>8.2} ms ({lo:.2}-{hi:.2})");
        };
        print!("to a file: write_file");
        to_file(&|| glider::write_file(&path, doc.root(), 10).unwrap());
        print!("to a file: to_json, then fs::write");
        to_file(&|| std::fs::write(&path, doc.root().to_json(10)).unwrap());
        let _ = std::fs::remove_file(&path);
    }
    {
        let tree: sonic_rs::Value = sonic_rs::from_slice(bytes).unwrap();
        report("sonic-rs", || sonic_rs::to_vec(&tree).unwrap());
    }
    {
        let tree: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        report("serde_json", || serde_json::to_vec(&tree).unwrap());
    }
    extern "C" fn written(json: *const u8, len: usize) {
        // SAFETY: the C++ side passes a string that lives through the call.
        print_written(unsafe { std::slice::from_raw_parts(json, len) });
    }
    use std::io::Write;
    print!("{:<16}", "simdjson-dom");
    std::io::stdout().flush().unwrap();
    let mut times = vec![0.0; RUNS];
    // SAFETY: `padded` has the padding, and `times` has room for every run.
    let ok = unsafe { simdjson_write(padded.as_ptr(), len, RUNS, times.as_mut_ptr(), written) };
    assert!(ok, "simdjson failed");
    let [lo, mid, hi] = spread(times);
    println!("  {mid:>8.2} ms ({lo:.2}-{hi:.2})");
}

/// The 10th, 50th and 90th percentiles, in milliseconds.
fn spread(mut v: Vec<f64>) -> [f64; 3] {
    v.sort_by(f64::total_cmp);
    [0.1, 0.5, 0.9].map(|q| v[((v.len() - 1) as f64 * q).round() as usize] * 1e3)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, parser, file] = &args[..]
        && flag == "--child"
    {
        return child(parser, file);
    }
    match &args[..] {
        [flag, parser, file] if flag == "--once" => return once(parser, file),
        [flag, how, file] if flag == "--whole" => return whole(how, file),
        [flag, threads, file, keys @ ..] if flag == "--stream" => {
            return stream(threads.parse().unwrap(), file, keys);
        }
        [flag, parser, threads, file] if flag == "--lines" => {
            return lines(parser, threads.parse().unwrap(), file);
        }
        [flag, file, keys @ ..] if flag == "--serde-stream" => return serde_stream(file, keys),
        [flag, file] if flag == "--verify" => return verify(file),
        [flag, file] if flag == "--many" => return many(file),
        [flag, files @ ..] if flag == "--write" => return files.iter().for_each(|f| write(f)),
        _ => {}
    }
    let files = if args.is_empty() {
        ["citylots", "fda_events"]
            .map(|f| format!("{}/../data/{f}.json", env!("CARGO_MANIFEST_DIR")))
            .to_vec()
    } else {
        args
    };
    let kernel = unsafe { std::ffi::CStr::from_ptr(simdjson_kernel()) };
    println!("simdjson kernel: {}", kernel.to_str().unwrap());
    let exe = std::env::current_exe().unwrap();
    for file in &files {
        let size = std::fs::metadata(file).expect("run fetch.sh first").len() as f64;
        println!(
            "\n{} ({:.1} MB)",
            file.rsplit('/').next().unwrap(),
            size / 1e6
        );
        println!(
            "{:<20} {:>26} {:>7} {:>26} {:>8}",
            "", "parse ms (p10-p90)", "GB/s", "total ms (p10-p90)", "peak MB"
        );
        let mut results = vec![(Vec::new(), Vec::new(), 0usize); PARSERS.len()];
        let mut digest: Option<String> = None;
        for round in 0..ROUNDS {
            for i in 0..PARSERS.len() {
                let i = (i + round * 4) % PARSERS.len();
                let out = Command::new(&exe)
                    .args(["--child", PARSERS[i], file])
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}: {}",
                    PARSERS[i],
                    String::from_utf8_lossy(&out.stderr)
                );
                let out = String::from_utf8(out.stdout).unwrap();
                let mut lines = out.lines();
                let sum = lines.next().unwrap().to_string();
                let expected = digest.get_or_insert_with(|| sum.clone());
                if *expected != sum {
                    println!("!! {} read different data: {sum} / {expected}", PARSERS[i]);
                }
                results[i].2 = results[i].2.max(lines.next().unwrap().parse().unwrap());
                for line in lines {
                    let (parse, total) = line.split_once(' ').unwrap();
                    results[i].0.push(parse.parse::<f64>().unwrap());
                    results[i].1.push(total.parse::<f64>().unwrap());
                }
            }
        }
        for (name, (parse, total, peak)) in PARSERS.iter().zip(results) {
            let show = |[lo, mid, hi]: [f64; 3]| format!("{mid:.2} ({lo:.2}-{hi:.2})");
            let parse = spread(parse);
            let (parse_text, speed) = if parse[1] == 0.0 {
                ("-".into(), "-".into())
            } else {
                (show(parse), format!("{:.2}", size / parse[1] / 1e6))
            };
            println!(
                "{name:<20} {parse_text:>26} {speed:>7} {:>26} {:>8.0}",
                show(spread(total)),
                peak as f64 / 1e6
            );
        }
    }
}

/// Reads every value of a list's items, without keeping the file in memory.
fn stream(threads: usize, file: &str, keys: &[String]) {
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let sums = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
    let start = Instant::now();
    let count = glider::for_each(file.as_ref(), &keys, threads, |item| {
        let mut sum = Sum::default();
        walk_glider(item, &mut sum);
        for (total, n) in sums.iter().zip([sum.nodes, sum.text, sum.numbers]) {
            total.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let seconds = start.elapsed().as_secs_f64();
    let speed = std::fs::metadata(file).unwrap().len() as f64 / seconds / 1e9;
    println!("{count:?} items in {seconds:.2} s, {speed:.2} GB/s, sums {sums:?}");
}

/// The usual way to read a Wikidata dump: each line is a document, apart from
/// the brackets around them all and the commas between them. With `none`, only
/// reads the file.
fn lines(parser: &str, threads: usize, file: &str) {
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    const PIECE: usize = 4 << 20;
    let sums = [const { AtomicU64::new(0) }; 4];
    let next = AtomicUsize::new(0);
    let start = Instant::now();
    let input = std::fs::File::open(file).unwrap();
    let len = input.metadata().unwrap().len() as usize;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut buffer = Vec::new();
                let (mut sum, mut count) = (Sum::default(), 0);
                loop {
                    // The lines that start in this piece. The byte before it
                    // tells whether one starts at its first byte.
                    let from = next.fetch_add(PIECE, Relaxed);
                    if from >= len {
                        break;
                    }
                    let base = from.saturating_sub(1);
                    let to = (from + PIECE).min(len) - base;
                    buffer.resize(to, 0);
                    input.read_exact_at(&mut buffer, base as u64).unwrap();
                    if parser == "none" {
                        continue;
                    }
                    let mut at = if from == 0 {
                        0
                    } else {
                        memchr(&buffer).map_or(to, |i| i + 1)
                    };
                    while at < to {
                        let mut checked = at;
                        let stop = loop {
                            if let Some(i) = memchr(&buffer[checked..]) {
                                break checked + i;
                            }
                            checked = buffer.len();
                            let more = (1 << 20).min(len - base - checked);
                            if more == 0 {
                                break checked;
                            }
                            buffer.resize(checked + more, 0);
                            let rest = &mut buffer[checked..];
                            input.read_exact_at(rest, (base + checked) as u64).unwrap();
                        };
                        let line = &buffer[at..stop];
                        let line = line.strip_suffix(b",").unwrap_or(line);
                        if line.len() > 1 {
                            count += 1;
                            match parser {
                                "sonic-rs" => {
                                    let value: sonic_rs::Value =
                                        sonic_rs::from_slice(line).unwrap();
                                    walk_sonic(&value, &mut sum);
                                }
                                "serde_json" => {
                                    let value: serde_json::Value =
                                        serde_json::from_slice(line).unwrap();
                                    walk_serde(&value, &mut sum);
                                }
                                _ => {
                                    let text = std::str::from_utf8(line).unwrap();
                                    walk_glider(
                                        glider::parse_sequential(text).unwrap().root(),
                                        &mut sum,
                                    );
                                }
                            }
                        }
                        at = stop + 1;
                    }
                }
                for (total, n) in sums.iter().zip([sum.nodes, sum.text, sum.numbers, count]) {
                    total.fetch_add(n, Relaxed);
                }
            });
        }
    });
    let seconds = start.elapsed().as_secs_f64();
    let [nodes, text, numbers, count] = sums.map(AtomicU64::into_inner);
    let speed = len as f64 / seconds / 1e9;
    println!("{count} lines in {seconds:.2} s, {speed:.2} GB/s, sums [{nodes}, {text}, {numbers}]");
}

fn memchr(bytes: &[u8]) -> Option<usize> {
    let start = bytes.as_ptr();
    // SAFETY: it reads no more than the length, and what it finds is within.
    let found = unsafe { libc::memchr(start.cast(), b'\n' as i32, bytes.len()) };
    (!found.is_null()).then(|| found as usize - start as usize)
}

/// The usual way to go through a list in a big file with serde: one thread,
/// one item in memory at a time.
fn serde_stream(file: &str, keys: &[String]) {
    use serde_json::de::{Deserializer, SliceRead};
    use serde_json::value::Value;

    struct Seed<'k, 's>(&'k [String], &'s mut Sum, &'s mut u64);
    impl<'de> serde::de::DeserializeSeed<'de> for Seed<'_, '_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, input: D) -> Result<(), D::Error> {
            match self.0 {
                [] => input.deserialize_seq(self),
                _ => input.deserialize_map(self),
            }
        }
    }
    impl<'de> serde::de::Visitor<'de> for Seed<'_, '_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list at the path")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
            while let Some(item) = items.next_element::<Value>()? {
                walk_serde(&item, self.1);
                *self.2 += 1;
            }
            Ok(())
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut members: A) -> Result<(), A::Error> {
            while let Some(key) = members.next_key::<String>()? {
                if key == self.0[0] {
                    members.next_value_seed(Seed(&self.0[1..], self.1, self.2))?;
                } else {
                    members.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(())
        }
    }

    let start = Instant::now();
    let input = std::fs::File::open(file).unwrap();
    let len = input.metadata().unwrap().len() as usize;
    let bytes = unsafe {
        use std::os::fd::AsRawFd;
        let (read, private) = (libc::PROT_READ, libc::MAP_PRIVATE);
        let at = libc::mmap(
            std::ptr::null_mut(),
            len,
            read,
            private,
            input.as_raw_fd(),
            0,
        );
        assert!(at != libc::MAP_FAILED);
        std::slice::from_raw_parts(at as *const u8, len)
    };
    let (mut sum, mut count) = (Sum::default(), 0);
    let mut input = Deserializer::new(SliceRead::new(bytes));
    serde::de::DeserializeSeed::deserialize(Seed(keys, &mut sum, &mut count), &mut input).unwrap();
    input.end().unwrap();
    let seconds = start.elapsed().as_secs_f64();
    let speed = len as f64 / seconds / 1e9;
    let Sum {
        nodes,
        text,
        numbers,
    } = sum;
    println!(
        "Ok({count}) items in {seconds:.2} s, {speed:.2} GB/s, sums [{nodes}, {text}, {numbers}]"
    );
}
