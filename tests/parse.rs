use glider::{
    MAX_DEPTH, Value, parse_blocks, parse_bytes_with_threads, parse_sequential, parse_with_threads,
};

const DOCS: &[&str] = &[
    r#"[{"a": 1}, {"key": "value"}, {"a": 1}, {"k": [1, 2, {"z": null}]}]"#,
    r#" {"a":{"b":{"c":[1,[2,[3,[4,5],6],7],8]},"d":true},"e":[],"f":{},"g":[{}, []]} "#,
    r#"["\", \"", "a\\", ",", "\\\\\"", "{\"a\": 1}, {", "[1,2]", "\u00e9,\ud83d\ude00", "é,😀"]"#,
    r#"[0, -0, -1, 12.5, 1e3, -2.5E-3, 9223372036854775807, -9223372036854775808,
        18446744073709551615, 18446744073709551616, 0.1, 123456789012345678901234567890, 1.7976931348623157e308]"#,
    r#"{"a":1,"a":2,"":3}"#,
    r#""just, a, string""#,
    "42",
    "[]",
    "[[],[],[[]]]",
    // Invalid documents.
    "",
    " ",
    "1,2",
    "[1,]",
    "[,1]",
    "[1,,2]",
    "{\"a\":1,}",
    "{\"a\"}",
    "{\"a\":}",
    "{1:2}",
    "[1 2]",
    "[1,2",
    "1]",
    "[1,2]]",
    "[1,2}",
    "{\"a\":1,\"b\":2]",
    "{\"a\":1,2}",
    "[1,\"b\":2]",
    "[1,2],3",
    "{\"a\":1,\"b\":2},\"c\":3",
    "[1,2],",
    "\"a\":1",
    "[01]",
    "[1.]",
    "[.5]",
    "[-]",
    "[1e]",
    "[1e999]",
    "[tru,1]",
    "[truex,1]",
    "[\"a\nb\",1]",
    "[\"a,1]",
    "[\"\\x\",1]",
    "[\"\\ud800\",1]",
    "[\\\",1,\"]",
    "[1,\\\"2,3\"]",
];

fn same(ours: Value, theirs: &serde_json::Value) -> bool {
    use serde_json::Value as S;
    match (ours, theirs) {
        (Value::Null, S::Null) => true,
        (Value::Bool(a), S::Bool(b)) => a == *b,
        (Value::Int(a), S::Number(b)) => b.as_i64() == Some(a),
        (Value::UInt(a), S::Number(b)) => b.as_i64().is_none() && b.as_u64() == Some(a),
        (Value::Float(a), S::Number(b)) => {
            b.is_f64() && b.as_f64().unwrap().to_bits() == a.to_bits()
        }
        (Value::String(a), S::String(b)) => a == b,
        (Value::Array(a), S::Array(b)) => {
            a.iter().count() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), S::Object(b)) => {
            a.iter().all(|(k, _)| b.contains_key(k))
                && b.iter()
                    .all(|(k, v)| ours.get(k).is_some_and(|o| same(o, v)))
        }
        _ => false,
    }
}

fn check_against_serde(text: &str) {
    match (parse_sequential(text), serde_json::from_str(text)) {
        (Ok(a), Ok(b)) => assert!(same(a.root(), &b), "different value for {text:?}: {a:?}"),
        (Err(_), Err(_)) => {}
        (a, b) => panic!("disagree on {text:?}: {a:?} / {b:?}"),
    }
}

fn check_split(text: &str, offsets: &[usize]) {
    let parsed = parse_blocks(text, offsets, 1);
    assert_eq!(
        parsed,
        parse_sequential(text).ok(),
        "{text:?} split at {offsets:?}"
    );
    if let Some(document) = parsed {
        check_parts(document.root());
    }
}

/// The parts of every container, joined, must be its children. Returns the
/// largest number of parts.
fn check_parts(value: Value) -> usize {
    let (parts, below) = match value {
        Value::Array(array) => {
            let parts: Vec<Vec<Value>> = array.parts().map(|part| part.iter().collect()).collect();
            assert!(parts.len() == 1 || parts.iter().all(|part| !part.is_empty()));
            assert!(array.parts().all(|part| part.parts().count() == 1));
            assert!(parts.iter().flatten().copied().eq(array.iter()));
            (parts.len(), array.iter().map(check_parts).max())
        }
        Value::Object(object) => {
            let parts: Vec<Vec<(&str, Value)>> =
                object.parts().map(|part| part.iter().collect()).collect();
            assert!(parts.len() == 1 || parts.iter().all(|part| !part.is_empty()));
            assert!(object.parts().all(|part| part.parts().count() == 1));
            assert!(parts.iter().flatten().copied().eq(object.iter()));
            (
                parts.len(),
                object.iter().map(|(_, v)| check_parts(v)).max(),
            )
        }
        _ => (0, None),
    };
    parts.max(below.unwrap_or(0))
}

/// Text that looks like JSON inside strings, so that both readings can parse.
#[test]
fn misleading_strings() {
    let numbers = format!("[\"{}\",1]", "1,2,".repeat(5000));
    let commas = format!("[{}1]", "\",\",".repeat(5000));
    let prose = format!("[\"{}\",1]", "well, yes, ".repeat(5000));
    let plain = format!("[{}1]", "1,2,".repeat(5000));
    for text in [numbers, commas, prose, plain] {
        for shift in 0..8 {
            let third = text.len() / 3 + shift;
            check_split(&text, &[third, 2 * third]);
        }
    }
}

#[test]
fn matches_serde() {
    DOCS.iter().for_each(|text| check_against_serde(text));
}

#[test]
fn split_anywhere() {
    for text in DOCS {
        for a in 0..=text.len() {
            check_split(text, &[a]);
            for b in a..=text.len() {
                check_split(text, &[a, b]);
            }
        }
        check_split(text, &(0..text.len()).collect::<Vec<_>>());
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

/// Damages documents at random: every split must still agree with serde.
#[test]
fn fuzz_mutations() {
    const BYTES: &[u8] = b"\"\"\\,,:[]{}01-.e nt\n";
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut valid = 0;
    for _ in 0..200_000 {
        let mut bytes = DOCS[rng.below(DOCS.len())].as_bytes().to_vec();
        for _ in 0..rng.below(4) {
            let at = rng.below(bytes.len() + 1);
            let byte = BYTES[rng.below(BYTES.len())];
            match rng.below(3) {
                0 => bytes.insert(at, byte),
                1 if at < bytes.len() => bytes[at] = byte,
                _ if at < bytes.len() => drop(bytes.remove(at)),
                _ => {}
            }
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        check_against_serde(&text);
        valid += parse_sequential(&text).is_ok() as usize;
        let mut offsets: Vec<usize> = (0..rng.below(6))
            .map(|_| rng.below(text.len() + 1))
            .collect();
        offsets.sort_unstable();
        check_split(&text, &offsets);
    }
    assert!(valid > 10_000, "only {valid} valid documents");
}

#[test]
fn depth_limit() {
    let nested = |depth: usize| format!("{}1,2{}", "[0,".repeat(depth), ",3]".repeat(depth));
    for depth in [MAX_DEPTH - 1, MAX_DEPTH, MAX_DEPTH + 1, 100_000] {
        let text = nested(depth);
        let offsets: Vec<usize> = (1..50).map(|i| text.len() * i / 50).collect();
        assert_eq!(parse_sequential(&text).is_ok(), depth <= MAX_DEPTH);
        check_split(&text, &offsets);
    }
}

#[test]
fn large_document_on_threads() {
    let mut text = String::from("{\"rows\":[");
    for i in 0..50_000 {
        if i > 0 {
            text.push(',');
        }
        text += &format!(
            r#"{{"id":{i},"name":"r\"{i}, \\","tags":["a","b,"],"pos":[{}.5,-{i}]}}"#,
            i
        );
    }
    text += "],\"end\":true}";
    assert!(text.len() > 2_000_000);
    let expected = parse_sequential(&text).unwrap();
    check_against_serde(&text);
    for threads in [2, 3, 8, 16] {
        assert_eq!(parse_with_threads(&text, threads).unwrap(), expected);
    }
    let row = expected.root().get("rows").unwrap().at(49_999).unwrap();
    assert_eq!(row.get("id"), Some(Value::Int(49_999)));
    // Several blocks prove that this did not come from the sequential fallback.
    assert!(parse_with_threads(&text, 8).unwrap().block_count() > 1);
}

/// Strings and numbers that do not fit in one word of the tape.
#[test]
fn large_scalars() {
    let long = "x".repeat(17 << 20);
    let text = format!(r#"["{long}","\n{long}",{{"{long}":1}},"after"]"#);
    check_against_serde(&text);
    check_split(&text, &[text.len() / 3, text.len() - 5]);
    for n in [1i64 << 59, 1 << 58, i64::MAX] {
        for n in [n - 1, n, -n - 1, -n, -n + 1] {
            check_against_serde(&format!("[{n},{n}]"));
        }
    }
}

#[test]
fn bytes_on_threads() {
    let text = format!("[{}1]", "\"é€😀\",".repeat(100_000));
    let expected = parse_sequential(&text).unwrap();
    for threads in [1, 2, 3, 8] {
        assert_eq!(
            parse_bytes_with_threads(text.as_bytes(), threads).unwrap(),
            expected
        );
        for at in [2, text.len() / 2, text.len() - 5] {
            let mut bytes = text.clone().into_bytes();
            bytes[at] = 0xFF;
            let error = parse_bytes_with_threads(&bytes, threads).unwrap_err();
            let valid_up_to = std::str::from_utf8(&bytes).unwrap_err().valid_up_to();
            assert_eq!(
                (error.kind, error.offset),
                (glider::ErrorKind::BadUtf8, valid_up_to)
            );
        }
    }
}

#[test]
fn read_in_parts() {
    let mut text = String::from("{\"rows\":[");
    for i in 0..60_000 {
        text += &format!(r#"{{"id":{i},"tags":["a",[{i}],"b"]}},"#);
    }
    text += "null],\"index\":{";
    for i in 0..60_000 {
        text += &format!(r#""k{i}":[{i},{i}],"#);
    }
    text += "\"end\":0}}";
    let document = parse_with_threads(&text, 4).unwrap();
    assert!(check_parts(document.root()) > 3);
    let Some(Value::Array(rows)) = document.root().get("rows") else {
        panic!()
    };
    let ids = rows.map_parts(4, |part| {
        part.iter()
            .filter_map(|row| row.get("id"))
            .collect::<Vec<_>>()
    });
    assert!(ids.len() > 3);
    assert!(ids.into_iter().flatten().eq((0..60_000).map(Value::Int)));
    let Some(Value::Object(index)) = document.root().get("index") else {
        panic!()
    };
    let counts = index.map_parts(4, |part| part.iter().count());
    assert!(counts.len() > 3);
    assert_eq!(counts.iter().sum::<usize>(), 60_001);
}

/// Escapes in every order and place, whole and cut short, also where the index
/// goes from one batch of 4096 bytes to the next.
#[test]
fn escapes_match_serde() {
    let pieces = [
        "\\u0392",
        "\\u03AD",
        "\\u20ac",
        "\\u0041",
        "\\u0000",
        "\\ud83d\\ude00",
        "\\n",
        "\\\\",
        "\\\"",
        "\\/",
        "a",
        "é, ",
        "\\ud83d",
        "\\ude00",
        "\\u12",
        "\\u12g4",
        "\\x",
        "\n",
        "\\",
    ];
    let mut texts = Vec::new();
    for a in pieces {
        for b in pieces {
            for c in pieces {
                texts.push(format!("{a}{b}{c}"));
                texts.push(format!("{a}{a}{a}{b}{c}{c}"));
            }
        }
    }
    let check = |json: &str| {
        let theirs = serde_json::from_str::<Vec<String>>(json).ok();
        let ours = glider::parse_sequential(json).ok().map(|doc| {
            let Value::Array(array) = doc.root() else {
                panic!("not an array")
            };
            let text = |value| match value {
                Value::String(text) => text.to_string(),
                _ => panic!("not a string"),
            };
            array.iter().map(text).collect::<Vec<_>>()
        });
        assert_eq!(ours, theirs, "{:?}", json.trim_start());
    };
    for text in &texts {
        check(&format!("[\"{text}\",\"after\"]"));
        check(&format!("[\"{text}"));
    }
    let run = "\\u0392\\u03ad\\u03bb\\ud83d\\ude00\\u03b3x\\n\\u03bf";
    for shift in 4000..4110 {
        check(&format!("{}[\"{run}\",\"{run}{run}\"]", " ".repeat(shift)));
        check(&format!("{}[\"{run}", " ".repeat(shift)));
    }
}

/// Writing gives the text without spaces, wherever the blocks are.
#[test]
fn write_split_anywhere() {
    let docs = [
        r#"[{"a":1},{"key":"value"},{"a":1},{"k":[1,2,{"z":null}]}]"#,
        r#"{"a":{"b":{"c":[1,[2,[3,[4,5],6],7],8]},"d":true},"e":[],"f":{},"g":[{},[]]}"#,
        r#"["\", \"","a\\",",","{\"a\": 1}, {","[1,2]","é,😀","\b\f\n\r\t\u0001\u001f",""]"#,
        "[0,-0.0,-1,12.50,0.05,-0.001,1.0,0.0,9223372036854775807,18446744073709551615,1e300,1e-7]",
        r#"{"a":1,"a":2,"":3}"#,
        "[[[[1,[2,3]]]],[[4,[5,[6,7]]]]]",
        "[]",
        "{}",
        r#""just, \"a\", string""#,
        "42",
        "-1.5",
        "null",
    ];
    fn check_below(value: Value) {
        let json = value.to_json(2);
        assert_eq!(parse_sequential(&json).unwrap().root(), value, "{json}");
        match value {
            Value::Array(a) => {
                a.iter().for_each(check_below);
                // A part is written as a whole array.
                for part in a.parts() {
                    let items: Vec<String> = part.iter().map(|v| v.to_json(1)).collect();
                    let json = Value::Array(part).to_json(1);
                    let json = parse_sequential(&json).unwrap();
                    let items = format!("[{}]", items.join(","));
                    assert_eq!(json, parse_sequential(&items).unwrap());
                }
            }
            Value::Object(o) => {
                o.iter().for_each(|(_, v)| check_below(v));
                for part in o.parts() {
                    let json = Value::Object(part).to_json(1);
                    let json = parse_sequential(&json).unwrap();
                    assert_eq!(json.root(), Value::Object(part));
                }
            }
            _ => {}
        }
    }
    let path = std::env::temp_dir().join(format!("glider-write-{}", std::process::id()));
    for text in docs {
        for a in 0..=text.len() {
            for b in a..=text.len() {
                if !text.is_char_boundary(a) || !text.is_char_boundary(b) {
                    continue;
                }
                let doc = parse_blocks(text, &[a, b], 1).unwrap();
                assert_eq!(doc.root().to_json(3), text, "split at {a}, {b}");
                check_below(doc.root());
            }
        }
        #[cfg(unix)]
        {
            let doc = parse_blocks(text, &[text.len() / 3, text.len() / 2], 1).unwrap();
            glider::write_file(&path, doc.root(), 3).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }
    let _ = std::fs::remove_file(&path);
    assert_eq!(Value::Float(f64::NAN).to_json(1), "null");
}

#[test]
fn write_on_threads() {
    let mut text = String::from("{\"list\":[");
    for i in 0..60_000 {
        text += &format!(r#"{{"id":{i},"x":-{i}.250,"s":"é \"{i}\"","n":[[],[{i},null]]}},"#);
    }
    text += "true]}";
    let doc = parse_with_threads(&text, 8).unwrap();
    assert!(doc.block_count() > 8);
    for threads in [0, 1, 3, 8] {
        assert!(doc.root().to_json(threads) == text, "{threads} threads");
    }
    #[cfg(unix)]
    {
        let path = std::env::temp_dir().join(format!("glider-threads-{}", std::process::id()));
        glider::write_file(&path, doc.root(), 8).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap() == text);
        // Fails without waiting forever.
        std::fs::remove_file(&path).unwrap();
        assert!(glider::write_file(&path.join("none"), doc.root(), 8).is_err());
    }
}
