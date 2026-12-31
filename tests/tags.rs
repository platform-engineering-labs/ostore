//! Which text is the version of an object, as each kind of store gives one.
//!
//! A tag that a store could not have given is one the object is not:
//! nothing is written on the condition that the object is it, and nothing is
//! asked of the store to find that out.
//!
//! The cases are test vectors: `testdata/vectors/tags.json` is written from
//! them, and another implementation is held to the same file.
//!
//!     cargo test --test tags -- --ignored regenerate_vectors

use ostore::Tag;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A case: `tag` as an `entity-tag`, which is the version that S3, Blob
/// Storage and a server give, or as a `generation`, which is the version
/// that Cloud Storage gives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    form: String,
    tag: String,
    /// `ok`, or `conflict`: what writing on the condition that the object
    /// is this tag answers, with nothing asked of the store.
    expect: String,
}

/// The cases, with what is expected of each written out by hand.
fn cases() -> Vec<Case> {
    let case = |form: &str, name: &str, tag: &str, expect: &str| Case {
        name: format!("{form}-{name}"),
        form: form.to_string(),
        tag: tag.to_string(),
        expect: expect.to_string(),
    };
    let (ok, no) = ("ok", "conflict");
    let e = "entity-tag";
    let g = "generation";
    vec![
        // "…" or W/"…", with ASCII from ! to ~ that is not " between
        case(e, "a-digest", "\"9b2cf535f27731c974343645a3985328\"", ok),
        case(e, "of-parts", "\"9b2cf535f27731c974343645a3985328-12\"", ok),
        case(e, "a-number", "\"0x8DC1A2B3C4D5E6F\"", ok),
        case(e, "nothing-between", "\"\"", ok),
        case(e, "signs", "\"a!#$%&'()*+,-./:;<=>?@[\\]^_`{|}~\"", ok),
        case(e, "weak", "W/\"abc\"", ok),
        case(e, "empty", "", no),
        case(e, "any", "*", no),
        case(e, "any-weak", "W/*", no),
        case(e, "no-quotes", "abc", no),
        case(e, "one-quote", "\"", no),
        case(e, "not-closed", "\"abc", no),
        case(e, "not-opened", "abc\"", no),
        case(e, "a-quote-within", "\"a\"b\"", no),
        case(e, "two-tags", "\"a\", \"b\"", no),
        case(e, "a-space-within", "\"a b\"", no),
        case(e, "a-space-before", " \"abc\"", no),
        case(e, "a-space-after", "\"abc\" ", no),
        case(e, "a-space-alone", " ", no),
        case(e, "a-tab-within", "\"a\tb\"", no),
        case(e, "a-newline-within", "\"a\nb\"", no),
        case(e, "not-ascii", "\"caf\u{e9}\"", no),
        case(e, "weak-in-lower-case", "w/\"abc\"", no),
        case(e, "weak-and-no-quotes", "W/abc", no),
        case(e, "weak-alone", "W/", no),
        case(e, "a-generation", "1700000000000000", no),
        // a number above zero, in decimal digits alone
        case(g, "one", "1", ok),
        case(g, "as-it-is-given", "1700000000000000", ok),
        case(g, "the-most", "9223372036854775807", ok),
        case(g, "zero", "0", no),
        case(g, "more-than-the-most", "9223372036854775808", no),
        case(g, "negative", "-1", no),
        case(g, "a-sign", "+1", no),
        case(g, "a-zero-before", "01", no),
        case(g, "zeros", "00", no),
        case(g, "empty", "", no),
        case(g, "any", "*", no),
        case(g, "a-space-before", " 1", no),
        case(g, "a-space-after", "1 ", no),
        case(g, "a-fraction", "1.5", no),
        case(g, "an-exponent", "1e3", no),
        case(g, "hexadecimal", "0x10", no),
        case(g, "other-digits", "\u{661}\u{662}", no),
        case(g, "an-entity-tag", "\"1\"", no),
        case(g, "a-word", "latest", no),
    ]
}

fn run(cases: &[Case]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");
    for case in cases {
        let tag = Tag(case.tag.clone());
        let is = match case.form.as_str() {
            "entity-tag" => tag.is_entity_tag(),
            "generation" => match tag.generation() {
                // the generation it is is the number it is written as
                Some(generation) => {
                    assert_eq!(generation.to_string(), case.tag, "{}", case.name);
                    assert!(generation > 0, "{}", case.name);
                    true
                }
                None => false,
            },
            other => panic!("{}: {other:?} is no form of tag", case.name),
        };
        let said = if is { "ok" } else { "conflict" };
        assert_eq!(said, case.expect, "{}", case.name);
    }
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/tags.json")
}

/// The file as it is written: a case to a line.
fn written(cases: &[Case]) -> String {
    let lines: Vec<String> = cases
        .iter()
        .map(|case| serde_json::to_string(case).unwrap())
        .collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

#[test]
fn tags() {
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
