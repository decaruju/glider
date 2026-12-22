//! cargo run --release --example bench -- [MB] [runs]
//! Reports the best run, building a full tree. Freeing it is timed apart.

use std::fmt::Write;
use std::hint::black_box;
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn records(size: usize) -> String {
    let mut out = String::from("[");
    let mut i = 0u64;
    while out.len() < size {
        let r = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20;
        let sep = if i == 0 { "" } else { "," };
        write!(
            out,
            r#"{sep}{{"id":{i},"name":"user {r}","email":"u{r}@example.com","active":{},"score":{}.{},"tags":["red","green","blue"],"address":{{"city":"Québec","zip":"{}"}},"note":"said \"hi\", then left"}}"#,
            r.is_multiple_of(2), r % 1000, r % 97, r % 99999
        ).unwrap();
        i += 1;
    }
    out + "]"
}

fn escapes(size: usize) -> String {
    let unit = r#"{"html":"<a href=\"x\">\n<\/a>\n"},"#;
    format!("[{}1]", unit.repeat(size / unit.len()))
}

/// Reads as valid JSON whether or not it starts inside a string.
fn commas(size: usize) -> String {
    format!("[{}1]", "\",\",".repeat(size / 4))
}

fn quoted_numbers(size: usize) -> String {
    let string = format!("\"{}\",", "1,2,".repeat(250_000));
    format!("[{}1]", string.repeat(size / string.len()))
}

fn numbers(size: usize) -> String {
    let mut out = String::from("{\"points\":[");
    let mut i = 0u64;
    while out.len() < size {
        let r = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 24;
        let sep = if i == 0 { "" } else { "," };
        write!(
            out,
            "{sep}[{}.{:06},-{}.{:06}]",
            r % 180,
            r % 999_983,
            r % 90,
            r % 999_979
        )
        .unwrap();
        i += 1;
    }
    out + "]}"
}

fn strings(size: usize) -> String {
    let line = "The quick brown fox jumps over the lazy dog. ".repeat(40);
    let mut out = String::from("[");
    while out.len() < size {
        if out.len() > 1 {
            out.push(',');
        }
        write!(out, "\"{line}\"").unwrap();
    }
    out + "]"
}

fn measure<T>(name: &str, bytes: usize, runs: usize, parse: impl Fn() -> T) {
    let (mut best, mut best_free) = (Duration::MAX, Duration::MAX);
    for _ in 0..runs {
        let start = Instant::now();
        let tree = black_box(parse());
        best = best.min(start.elapsed());
        let start = Instant::now();
        drop(tree);
        best_free = best_free.min(start.elapsed());
    }
    println!(
        "  {name:<22}{:>8.0} ms{:>8.2} GB/s   free {:>5.0} ms",
        best.as_secs_f64() * 1e3,
        bytes as f64 / best.as_secs_f64() / 1e9,
        best_free.as_secs_f64() * 1e3
    );
}

fn main() {
    let mut args = std::env::args()
        .skip(1)
        .map(|a| a.parse::<usize>().expect("a number"));
    let size = args.next().unwrap_or(100) * 1_000_000;
    let runs = args.next().unwrap_or(3);
    for (name, text) in [
        ("records", records(size)),
        ("numbers", numbers(size)),
        ("long strings", strings(size)),
        ("escapes", escapes(size)),
        ("only commas in strings", commas(size / 4)),
        ("numbers in strings", quoted_numbers(size / 4)),
    ] {
        println!("{name}, {} MB", text.len() / 1_000_000);
        let n = text.len();
        let text = text.as_str();
        for threads in [1, 2, 4, 8, 10] {
            measure(&format!("glider, {threads} threads"), n, runs, || {
                glider::parse_with_threads(text, threads).unwrap()
            });
        }
        measure("serde_json", n, runs, || {
            serde_json::from_str::<serde_json::Value>(text).unwrap()
        });
        simd_json_bench(text, runs);
    }
}

/// simd-json rewrites its input, so each run gets a copy, which is not timed.
fn simd_json_bench(text: &str, runs: usize) {
    let (mut best, mut best_free) = (Duration::MAX, Duration::MAX);
    for _ in 0..runs {
        let mut copy = text.as_bytes().to_vec();
        let start = Instant::now();
        let tree = black_box(simd_json::to_borrowed_value(&mut copy).unwrap());
        best = best.min(start.elapsed());
        let start = Instant::now();
        drop(tree);
        best_free = best_free.min(start.elapsed());
    }
    println!(
        "  {:<22}{:>8.0} ms{:>8.2} GB/s   free {:>5.0} ms",
        "simd-json",
        best.as_secs_f64() * 1e3,
        text.len() as f64 / best.as_secs_f64() / 1e9,
        best_free.as_secs_f64() * 1e3
    );
}
