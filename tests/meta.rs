//! What is said of an object when it is written, as its media type and its
//! `Cache-Control`: what a store is given of them, where one is empty.
//!
//! The cases are test vectors: `testdata/vectors/meta.json` is written from
//! them, and another implementation is held to the same file.
//!
//!     cargo test --test meta -- --ignored regenerate_vectors

use ostore::{MemoryStore, Meta, ObjectKey, Source, Store, When};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A case: the media type and the `Cache-Control` that are said, each of
/// which may be none, and what a store keeps of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    media_type: Option<String>,
    cache_control: Option<String>,
    expect: Kept,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    result: String,
    media_type: Option<String>,
    cache_control: Option<String>,
}

/// The cases, with what is expected of each written out by hand.
fn cases() -> Vec<Case> {
    let some = |text: &str| Some(text.to_string());
    let case = |name: &str,
                said: (Option<String>, Option<String>),
                kept: (Option<String>, Option<String>)| Case {
        name: name.to_string(),
        media_type: said.0,
        cache_control: said.1,
        expect: Kept {
            result: "ok".to_string(),
            media_type: kept.0,
            cache_control: kept.1,
        },
    };
    let json = "application/json";
    vec![
        case("nothing", (None, None), (None, None)),
        case("a-media-type", (some(json), None), (some(json), None)),
        case(
            "a-cache-control",
            (None, some("no-cache")),
            (None, some("no-cache")),
        ),
        case(
            "both",
            (some(json), some("public, max-age=31536000, immutable")),
            (some(json), some("public, max-age=31536000, immutable")),
        ),
        // an empty one is none
        case("an-empty-media-type", (some(""), None), (None, None)),
        case("an-empty-cache-control", (None, some("")), (None, None)),
        case("both-empty", (some(""), some("")), (None, None)),
        case(
            "an-empty-media-type-and-a-cache-control",
            (some(""), some("no-cache")),
            (None, some("no-cache")),
        ),
        case(
            "a-media-type-and-an-empty-cache-control",
            (some(json), some("")),
            (some(json), None),
        ),
        // and nothing else is: what is said is given as it is
        case("a-space", (some(" "), some(" ")), (some(" "), some(" "))),
        case(
            "as-it-is-written",
            (some("Text/HTML; charset=UTF-8"), some("No-Cache")),
            (some("Text/HTML; charset=UTF-8"), some("No-Cache")),
        ),
    ]
}

fn run(cases: &[Case]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let key = |text: &str| ObjectKey::new(text).unwrap();
    for case in cases {
        assert_eq!(case.expect.result, "ok", "{}", case.name);
        // said outright, and said as it is made
        let mut outright = Meta::none();
        outright.media_type = case.media_type.clone();
        outright.cache_control = case.cache_control.clone();
        let mut made = match &case.media_type {
            Some(media_type) => Meta::of(media_type.as_str()),
            None => Meta::none(),
        };
        if let Some(cache_control) = &case.cache_control {
            made = made.cache_control(cache_control.as_str());
        }
        assert_eq!(made.media_type, case.expect.media_type, "{}", case.name);
        assert_eq!(
            made.cache_control, case.expect.cache_control,
            "{}",
            case.name
        );
        for meta in [outright, made] {
            let store = MemoryStore::new();
            store.write(&key("a/one"), &file, &meta).unwrap();
            store
                .write_if(&key("a/two"), &file, &When::Absent, &meta)
                .unwrap();
            assert!(store.copy(&key("a/one"), &key("a/copy")).unwrap());
            for at in ["a/one", "a/two", "a/copy"] {
                assert_eq!(
                    store.media_type(&key(at)).unwrap(),
                    case.expect.media_type,
                    "{} {at}",
                    case.name
                );
                assert_eq!(
                    store.cache_control(&key(at)),
                    case.expect.cache_control,
                    "{} {at}",
                    case.name
                );
            }
        }
    }
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/meta.json")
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
fn media_types_and_cache_controls() {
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
