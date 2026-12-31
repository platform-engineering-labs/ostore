//! What may be said of an object when it is written, as names and their
//! values: which names and which values every store keeps.
//!
//! The cases are test vectors: `testdata/vectors/metadata.json` is written
//! from them, and another implementation is held to the same file.
//!
//!     cargo test --test metadata -- --ignored regenerate_vectors

use ostore::{FsStore, MemoryStore, Meta, ObjectKey, Source, Store, When};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A case: a name of metadata and its value, and whether a store takes
/// them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    metadata_name: String,
    value: String,
    /// `ok`, or the code of the error.
    expect: String,
}

/// The cases, with what is expected of each written out by hand.
fn cases() -> Vec<Case> {
    let case = |name: &str, metadata_name: &str, value: &str, expect: &str| Case {
        name: name.to_string(),
        metadata_name: metadata_name.to_string(),
        value: value.to_string(),
        expect: expect.to_string(),
    };
    let (ok, bad) = ("ok", "invalid-metadata");
    let name_of_64 = format!("a{}", "b".repeat(63));
    let name_of_65 = format!("a{}", "b".repeat(64));
    vec![
        // a name is 1 to 64 lower case letters, digits and hyphens, and
        // begins with a letter
        case("name-a-word", "digest", "x", ok),
        case("name-a-letter", "a", "x", ok),
        case("name-with-hyphens", "docker-content-digest", "x", ok),
        case("name-with-digits", "v2-part-10", "x", ok),
        case("name-ends-with-a-hyphen", "a-", "x", ok),
        case("name-two-hyphens", "a--b", "x", ok),
        case("name-of-64", &name_of_64, "x", ok),
        case("name-of-65", &name_of_65, "x", bad),
        case("name-empty", "", "x", bad),
        case("name-begins-with-a-digit", "2a", "x", bad),
        case("name-begins-with-a-hyphen", "-a", "x", bad),
        case("name-upper-case", "Digest", "x", bad),
        case("name-upper-case-within", "contentDigest", "x", bad),
        case("name-an-underscore", "content_digest", "x", bad),
        case("name-a-dot", "content.digest", "x", bad),
        case("name-a-space", "content digest", "x", bad),
        case("name-a-colon", "content:digest", "x", bad),
        case("name-not-ascii", "caf\u{e9}", "x", bad),
        case("name-a-newline", "a\nb", "x", bad),
        // a value is 1 to 1024 bytes of printable ASCII, with no space at
        // its beginning or its end
        case("value-a-digest", "digest", "sha256:0a1b2c", ok),
        case("value-a-character", "digest", "x", ok),
        case("value-spaces-within", "digest", "a b  c", ok),
        case(
            "value-every-sign",
            "digest",
            "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~",
            ok,
        ),
        case("value-upper-case", "digest", "SHA256:0A1B", ok),
        case("value-of-1024", "digest", &"v".repeat(1024), ok),
        case("value-of-1025", "digest", &"v".repeat(1025), bad),
        case("value-empty", "digest", "", bad),
        case("value-a-space-alone", "digest", " ", bad),
        case("value-begins-with-a-space", "digest", " a", bad),
        case("value-ends-with-a-space", "digest", "a ", bad),
        case("value-a-tab", "digest", "a\tb", bad),
        case("value-a-newline", "digest", "a\nb", bad),
        case("value-a-carriage-return", "digest", "a\r\nx-other: b", bad),
        case("value-a-nul", "digest", "a\0b", bad),
        case("value-a-delete", "digest", "a\u{7f}b", bad),
        case("value-not-ascii", "digest", "caf\u{e9}", bad),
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
    let key = ObjectKey::new("a/one").unwrap();
    for case in cases {
        let meta = Meta::none().with(case.metadata_name.as_str(), case.value.as_str());
        let said = match meta.check() {
            Ok(()) => "ok",
            Err(error) => error.code(),
        };
        assert_eq!(said, case.expect, "{}", case.name);

        // every store says the same when an object is written, and one
        // that is refused is not written
        let memory = MemoryStore::new();
        let directory = FsStore::new(dir.path().join(&case.name));
        let stores: [&dyn Store; 2] = [&memory, &directory];
        for store in stores {
            for conditional in [false, true] {
                let wrote = match conditional {
                    false => store.write(&key, &file, &meta),
                    true => store
                        .write_if(&key, &file, &When::Absent, &meta)
                        .map(|_| ()),
                };
                match wrote {
                    Ok(()) => assert_eq!(case.expect, "ok", "{}", case.name),
                    Err(error) => {
                        assert_eq!(case.expect, error.code(), "{}", case.name);
                        assert_eq!(store.metadata(&key).unwrap(), None, "{}", case.name);
                    }
                }
                store.delete(&key).unwrap();
            }
        }
        // and what is taken is kept as it was given
        if case.expect == "ok" {
            memory.write(&key, &file, &meta).unwrap();
            let kept = memory.metadata(&key).unwrap().unwrap();
            assert_eq!(kept.len(), 1, "{}", case.name);
            assert_eq!(kept[&case.metadata_name], case.value, "{}", case.name);
        }
    }
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/metadata.json")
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
fn names_and_values() {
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
fn what_is_wrong_with_metadata_is_said_and_a_value_is_not() {
    let error = Meta::none().with("Digest", "x").check().unwrap_err();
    assert_eq!(error.code(), "invalid-metadata");
    assert!(
        error.to_string().starts_with("invalid metadata: "),
        "{error}"
    );
    assert!(error.to_string().contains("\"Digest\""), "{error}");
    // a value may be a secret
    let error = Meta::none().with("token", "hunter2\n").check().unwrap_err();
    assert!(error.to_string().contains("\"token\""), "{error}");
    assert!(!error.to_string().contains("hunter2"), "{error}");
    // one name that is wrong among those that are not is enough
    let meta = Meta::none().with("a", "1").with("b_c", "2").with("d", "3");
    assert_eq!(meta.check().unwrap_err().code(), "invalid-metadata");
    // with nothing said there is nothing wrong
    Meta::none().check().unwrap();
    Meta::of("text/plain")
        .cache_control("no-cache")
        .check()
        .unwrap();
}
