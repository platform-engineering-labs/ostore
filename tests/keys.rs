//! Which text is the key of an object, and which is what keys begin with.
//!
//! The cases are test vectors: `testdata/vectors/keys.json` is written from
//! them, and another implementation is held to the same file.
//!
//!     cargo test --test keys -- --ignored regenerate_vectors

use ostore::{ObjectKey, Prefix};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A case: `text` as a `key` or as a `prefix`, and whether it is one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    kind: String,
    text: String,
    /// `ok`, or the code of the error.
    expect: String,
}

/// The cases, with what is expected of each written out by hand.
fn cases() -> Vec<Case> {
    let case = |kind: &str, name: &str, text: &str, expect: &str| Case {
        name: format!("{kind}-{name}"),
        kind: kind.to_string(),
        text: text.to_string(),
        expect: expect.to_string(),
    };
    let (ok, bad) = ("ok", "invalid-key");
    vec![
        // a key is parts with / between them, none of them empty, . or ..,
        // and with no \ and no NUL
        case("key", "one-part", "object", ok),
        case("key", "parts", "blobs/sha256/0a1b2c", ok),
        case("key", "a-name-that-begins-with-a-dot", ".marker", ok),
        case("key", "a-part-that-begins-with-dots", "a/..b/...", ok),
        case(
            "key",
            "signs",
            "a/app@1.0.0_20261221T093000Z-linux-arm64.tar",
            ok,
        ),
        case("key", "a-space", "a/b c", ok),
        case("key", "what-a-url-would-take-apart", "a/b?c#d%20e+f", ok),
        case("key", "not-ascii", "caf\u{e9}/\u{65e5}\u{672c}", ok),
        case("key", "a-colon", "a:b/c", ok),
        case("key", "empty", "", bad),
        case("key", "a-slash-alone", "/", bad),
        case("key", "begins-with-a-slash", "/a", bad),
        case("key", "ends-with-a-slash", "a/", bad),
        case("key", "an-empty-part", "a//b", bad),
        case("key", "a-dot-alone", ".", bad),
        case("key", "two-dots-alone", "..", bad),
        case("key", "a-part-that-is-a-dot", "a/./b", bad),
        case("key", "ends-with-a-dot", "a/.", bad),
        case("key", "a-part-that-is-two-dots", "a/../b", bad),
        case("key", "begins-with-two-dots", "../a", bad),
        case("key", "ends-with-two-dots", "a/..", bad),
        case("key", "a-backslash", "a\\b", bad),
        case("key", "a-backslash-between-parts", "a\\..\\b", bad),
        case("key", "a-nul", "a\0b", bad),
        // a prefix is how keys begin: every key, the keys under a
        // directory, or the keys that begin as a name does
        case("prefix", "every-key", "", ok),
        case("prefix", "a-directory", "blobs/", ok),
        case("prefix", "directories", "blobs/sha256/", ok),
        case("prefix", "the-beginning-of-a-name", "blobs/sha256/0a", ok),
        case("prefix", "a-name", "object", ok),
        case("prefix", "a-dot-at-its-end", "a/.", ok),
        case("prefix", "a-dot-alone", ".", ok),
        case("prefix", "begins-with-a-slash", "/a", bad),
        case("prefix", "a-slash-alone", "/", bad),
        case("prefix", "an-empty-part", "a//b", bad),
        case("prefix", "ends-with-two-slashes", "a//", bad),
        case("prefix", "a-part-that-is-a-dot", "a/./b", bad),
        case("prefix", "begins-with-a-dot-part", "./a", bad),
        case("prefix", "a-part-that-is-two-dots", "a/../b", bad),
        case("prefix", "begins-with-two-dots", "../a", bad),
        case("prefix", "ends-with-two-dots", "a/..", bad),
        case("prefix", "two-dots-alone", "..", bad),
        case("prefix", "a-backslash", "a\\", bad),
        case("prefix", "a-nul", "a\0", bad),
    ]
}

fn run(cases: &[Case]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");
    for case in cases {
        let got = match case.kind.as_str() {
            "key" => ObjectKey::new(case.text.as_str()).map(|key| key.to_string()),
            "prefix" => Prefix::new(case.text.as_str()).map(|prefix| prefix.to_string()),
            other => panic!("{}: {other:?} is no kind of case", case.name),
        };
        match got {
            // what is taken is kept as it was given
            Ok(kept) => {
                assert_eq!(case.expect, "ok", "{}", case.name);
                assert_eq!(kept, case.text, "{}", case.name);
            }
            Err(error) => assert_eq!(case.expect, error.code(), "{}", case.name),
        }
    }
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/keys.json")
}

/// The file as it is written: a case to a line, so that a changed case is a
/// changed line.
fn written(cases: &[Case]) -> String {
    let lines: Vec<String> = cases
        .iter()
        .map(|case| serde_json::to_string(case).unwrap())
        .collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

#[test]
fn keys_and_prefixes() {
    run(&cases());
}

/// The committed vectors are the ones the cases generate.
#[test]
fn vectors_on_disk() {
    let text = std::fs::read_to_string(path())
        .unwrap_or_else(|error| panic!("{}: {error}; run regenerate_vectors", path().display()));
    let on_disk: Vec<Case> = serde_json::from_str(&text).unwrap();
    run(&on_disk);
    assert!(
        on_disk == cases() && text == written(&cases()),
        "{} is not what the cases generate: run regenerate_vectors",
        path().display()
    );
}

#[test]
#[ignore = "rewrites the vectors"]
fn regenerate_vectors() {
    std::fs::create_dir_all(path().parent().unwrap()).unwrap();
    std::fs::write(path(), written(&cases())).unwrap();
}

#[test]
fn a_key_is_checked_once_and_a_prefix_is_not_a_key() {
    let k = |text: &str| -> ObjectKey { text.parse().unwrap() };
    let p = |text: &str| -> Prefix { text.parse().unwrap() };
    assert_eq!(k("a/one").as_str(), "a/one");
    assert_eq!(k("a/one"), "a/one");
    assert_eq!(k("a/one"), "a/one".to_string());
    assert_eq!(k("a/one").to_string(), "a/one");
    assert!(k("a/one").starts_with("a/"));
    assert!(k("a/one") < k("a/two") && k("a/two") < k("b"));
    assert_eq!(p("a/").as_str(), "a/");
    assert_eq!(p("a/").to_string(), "a/");
    assert_eq!(Prefix::all().as_str(), "");
    // the prefix that is a key lists the object alone, and what else begins
    // as it does
    assert_eq!(k("a/one").as_prefix().as_str(), "a/one");
}
