//! A store in an S3 bucket.
//!
//! The tests that reach S3 are run with a bucket to use, and credentials
//! that may read, write, delete and list in it:
//!
//!     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --test s3 -- --ignored
//!
//! Each uses a path of its own under the one that was given, and deletes
//! what it wrote.

#![cfg(feature = "s3")]

use ostore::{
    Got, Meta, ObjectKey, Prefix, S3Credentials, S3Store, Size, Source, Store, Tag, When, Wrote,
};
use std::time::SystemTime;

/// A key of a store.
fn k(text: &str) -> ObjectKey {
    text.parse().unwrap()
}

/// How keys begin, to list them by.
fn p(text: &str) -> Prefix {
    text.parse().unwrap()
}

#[test]
fn a_url_names_a_bucket_and_nothing_more() {
    for url in [
        "https://bucket/path",
        "bucket/path",
        "s3://",
        "s3:///path",
        "s3://KEY:SECRET@bucket/path",
        "s3://bucket/path?region=us-west-2",
        "s3://bucket/path#stable",
        "s3://bucket/a b",
    ] {
        let error = S3Store::new(url, S3Credentials::Ambient).unwrap_err();
        assert_eq!(error.code(), "invalid-store", "{url}");
        // a user that was put in a URL is not said back
        assert!(!error.to_string().contains("SECRET"), "{error}");
    }
    // what is said of a URL of another kind is said of that URL, without
    // its user
    let other = S3Store::new("https://KEY:SECRET@host/a/b", S3Credentials::Ambient).unwrap_err();
    assert!(other.to_string().contains("https://host/a/b"), "{other}");
    assert!(!other.to_string().contains("SECRET"), "{other}");
    let keys = S3Credentials::Keys {
        access_key_id: "AKIDEXAMPLE".to_string(),
        secret_access_key: "hunter2".to_string(),
        session_token: None,
    };
    let shown = format!("{keys:?}");
    assert!(
        !shown.contains("hunter2") && !shown.contains("AKID"),
        "{shown}"
    );
}

/// The URL of a store at a path of this test's own under the one that was
/// given.
fn url(test: &str) -> String {
    let bucket = std::env::var("OSTORE_S3_TEST").expect("OSTORE_S3_TEST names a bucket");
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}/tests/{test}-{at}", bucket.trim_end_matches('/'))
}

/// A store at a path of this test's own under the one that was given.
fn store(test: &str) -> S3Store {
    S3Store::new(&url(test), S3Credentials::Ambient).unwrap()
}

fn empty(store: &S3Store) {
    for object in store.list(&p("")).unwrap() {
        store.delete(&object.key).unwrap();
    }
    assert!(store.list(&p("")).unwrap().is_empty());
}

#[test]
#[ignore = "reaches S3"]
fn a_store_in_a_bucket() {
    let store = store("store");
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, contents: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let read = |key: &str, known: Option<&Tag>| {
        let mut out = Vec::new();
        let got = store.read_versioned(&k(key), known, &mut out).unwrap();
        (got, out)
    };
    let none = Meta::none();

    assert_eq!(read("a/one", None).0, Got::Missing);
    assert_eq!(store.size(&k("a/one")).unwrap(), Size::Missing);
    assert_eq!(store.media_type(&k("a/one")).unwrap(), None);
    store.delete(&k("a/one")).unwrap();

    // an object is written with its media type, and S3 says it back
    let json = Meta::of("application/vnd.example.index+json");
    store
        .write(&k("a/one"), &file("1", b"first"), &json)
        .unwrap();
    assert_eq!(
        store.media_type(&k("a/one")).unwrap().as_deref(),
        Some("application/vnd.example.index+json")
    );
    let mut plain = Vec::new();
    assert!(store.read(&k("a/one"), &mut plain).unwrap());
    assert_eq!(plain, b"first");
    assert!(!store.read(&k("a/none"), &mut plain).unwrap());
    assert_eq!(store.size(&k("a/one")).unwrap(), Size::Known(5));
    let (Got::Found(Some(first)), contents) = read("a/one", None) else {
        panic!()
    };
    assert_eq!(contents, b"first");
    assert_eq!(read("a/one", Some(&first)), (Got::Unchanged, Vec::new()));

    // written only if it is absent, or as it was read
    assert_eq!(
        store
            .write_if(&k("a/one"), &file("2", b"second"), &When::Absent, &none)
            .unwrap(),
        Wrote::Conflict
    );
    // A tag that is written as S3 writes one, and that the bucket did not
    // give: it is S3 that says the object is not it. One that is no entity
    // tag at all is not asked, and has a test of its own.
    let stale = Tag("\"00000000000000000000000000000000\"".to_string());
    assert!(stale.is_entity_tag());
    assert_eq!(
        store
            .write_if(
                &k("a/one"),
                &file("2", b"second"),
                &When::Is(stale.clone()),
                &none
            )
            .unwrap(),
        Wrote::Conflict
    );
    assert_eq!(read("a/one", None).1, b"first");
    // what was not written did not change what is said of the object
    assert_eq!(
        store.media_type(&k("a/one")).unwrap().as_deref(),
        Some("application/vnd.example.index+json")
    );
    let text = Meta::of("text/plain");
    assert_eq!(
        store
            .write_if(
                &k("a/one"),
                &file("2", b"second"),
                &When::Is(first.clone()),
                &text
            )
            .unwrap(),
        Wrote::Written
    );
    // an object that is written on a condition has its media type too
    assert_eq!(
        store.media_type(&k("a/one")).unwrap().as_deref(),
        Some("text/plain")
    );
    // which version it then is is read, and not said by the write
    let Got::Found(Some(second)) = read("a/one", None).0 else {
        panic!()
    };
    assert_ne!(first, second);
    assert_eq!(
        read("a/one", Some(&first)),
        (Got::Found(Some(second)), b"second".to_vec())
    );
    assert_eq!(
        store
            .write_if(&k("a/one"), &file("3", b"third"), &When::Is(first), &none)
            .unwrap(),
        Wrote::Conflict
    );
    assert!(
        store
            .write_if(&k("b/two"), &file("3", b"third"), &When::Absent, &text)
            .unwrap()
            == Wrote::Written
    );
    assert_eq!(
        store.media_type(&k("b/two")).unwrap().as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        store
            .write_if(&k("b/two"), &file("3", b"third"), &When::Absent, &none)
            .unwrap(),
        Wrote::Conflict
    );
    // on a condition that names a version, an object that is gone is not written
    assert_eq!(
        store
            .write_if(&k("b/gone"), &file("3", b"third"), &When::Is(stale), &none)
            .unwrap(),
        Wrote::Conflict
    );
    store.write(&k("a/three"), &file("4", b""), &none).unwrap();
    // S3 has a media type of its own for an object that was written with none
    assert!(store.media_type(&k("a/three")).unwrap().is_some());

    // an object from an offset to its end
    let from = |key: &str, offset: u64| {
        let mut out = Vec::new();
        let there = store.read_from(&k(key), offset, &mut out).unwrap();
        (there, out)
    };
    assert_eq!(from("a/one", 0), (true, b"second".to_vec()));
    assert_eq!(from("a/one", 2), (true, b"cond".to_vec()));
    assert_eq!(from("a/one", 5), (true, b"d".to_vec()));
    // at its end and past it there is nothing of it, and it is there
    assert_eq!(from("a/one", 6), (true, Vec::new()));
    assert_eq!(from("a/one", 6000), (true, Vec::new()));
    assert_eq!(from("a/three", 0), (true, Vec::new()));
    assert_eq!(from("a/three", 1), (true, Vec::new()));
    assert_eq!(from("a/none", 0), (false, Vec::new()));
    assert_eq!(from("a/none", 3), (false, Vec::new()));

    // a copy is made in the bucket, with the media type of what it is a
    // copy of, over whatever is there
    assert!(store.copy(&k("a/one"), &k("c/copy")).unwrap());
    assert_eq!(read("c/copy", None).1, b"second");
    assert_eq!(
        store.media_type(&k("c/copy")).unwrap().as_deref(),
        Some("text/plain")
    );
    store
        .write(&k("a/typed"), &file("5", b"{}"), &json)
        .unwrap();
    assert!(store.copy(&k("a/typed"), &k("c/copy")).unwrap());
    assert_eq!(read("c/copy", None).1, b"{}");
    assert_eq!(
        store.media_type(&k("c/copy")).unwrap().as_deref(),
        Some("application/vnd.example.index+json")
    );
    // of an object that is not there, there is none, and nothing changes
    assert!(!store.copy(&k("a/none"), &k("c/copy")).unwrap());
    assert!(!store.copy(&k("a/none"), &k("c/other")).unwrap());
    assert_eq!(read("c/copy", None).1, b"{}");
    assert_eq!(store.size(&k("c/other")).unwrap(), Size::Missing);
    // and an object copied to its own key is as it was
    assert!(store.copy(&k("a/one"), &k("a/one")).unwrap());
    assert!(!store.copy(&k("a/none"), &k("a/none")).unwrap());
    assert_eq!(read("a/one", None).1, b"second");
    // a key that a URL would take apart is copied as it is
    store
        .write(&k("d/a b+c@d?e#f%20g"), &file("6", b"odd"), &text)
        .unwrap();
    assert!(
        store
            .copy(&k("d/a b+c@d?e#f%20g"), &k("d/caf\u{e9} copy"))
            .unwrap()
    );
    assert_eq!(read("d/caf\u{e9} copy", None).1, b"odd");
    store.delete(&k("d/a b+c@d?e#f%20g")).unwrap();
    store.delete(&k("d/caf\u{e9} copy")).unwrap();
    store.delete(&k("a/typed")).unwrap();
    store.delete(&k("c/copy")).unwrap();
    assert_eq!(store.size(&k("c/copy")).unwrap(), Size::Missing);

    // What whoever writes an object says of it besides, as names and their
    // values: the bucket keeps them, and a copy has them.
    let said = Meta::of("application/json")
        .cache_control("no-cache")
        .with("docker-content-digest", "sha256:0a1b2c")
        .with("built-by", "a b");
    assert_eq!(store.metadata(&k("s/none")).unwrap(), None);
    store
        .write(&k("s/said"), &file("s1", b"{}"), &said)
        .unwrap();
    assert_eq!(
        store.metadata(&k("s/said")).unwrap().unwrap(),
        said.metadata
    );
    assert_eq!(
        store.media_type(&k("s/said")).unwrap().as_deref(),
        Some("application/json")
    );
    assert!(store.copy(&k("s/said"), &k("s/copy")).unwrap());
    assert_eq!(
        store.metadata(&k("s/copy")).unwrap().unwrap(),
        said.metadata
    );
    // an object that is written on a condition has them too
    assert_eq!(
        store
            .write_if(&k("s/if"), &file("s1", b"{}"), &When::Absent, &said)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(store.metadata(&k("s/if")).unwrap().unwrap(), said.metadata);
    let other = Meta::none().with("a", "1");
    assert_eq!(
        store
            .write_if(&k("s/if"), &file("s2", b"[]"), &When::Absent, &other)
            .unwrap(),
        Wrote::Conflict
    );
    assert_eq!(store.metadata(&k("s/if")).unwrap().unwrap(), said.metadata);
    let mut out = Vec::new();
    let Got::Found(Some(tag)) = store.read_versioned(&k("s/if"), None, &mut out).unwrap() else {
        panic!()
    };
    assert_eq!(
        store
            .write_if(&k("s/if"), &file("s2", b"[]"), &When::Is(tag), &other)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(store.metadata(&k("s/if")).unwrap().unwrap(), other.metadata);
    // one that is written with none has none, and so has one that is
    // written again with none
    assert!(store.metadata(&k("a/one")).unwrap().unwrap().is_empty());
    store
        .write(&k("s/said"), &file("s1", b"{}"), &none)
        .unwrap();
    assert!(store.metadata(&k("s/said")).unwrap().unwrap().is_empty());
    assert_eq!(
        store.metadata(&k("s/copy")).unwrap().unwrap(),
        said.metadata
    );
    // what no store keeps is refused before anything is asked of the bucket
    let wrong = Meta::none().with("content_digest", "x");
    let error = store
        .write(&k("s/wrong"), &file("s1", b"{}"), &wrong)
        .unwrap_err();
    assert_eq!(error.code(), "invalid-metadata");
    assert_eq!(store.size(&k("s/wrong")).unwrap(), Size::Missing);
    for key in ["s/said", "s/copy", "s/if"] {
        store.delete(&k(key)).unwrap();
    }

    // An object that is named as a folder, which is what answers a request
    // for a path that ends in `/` where the bucket is served: it is held as
    // any other object is.
    let v2 = ObjectKey::folder("api/v2/").unwrap();
    let served = Meta::of("application/json").cache_control("no-cache");
    assert_eq!(store.size(&v2).unwrap(), Size::Missing);
    let mut out = Vec::new();
    assert!(!store.read(&v2, &mut out).unwrap());
    store.write(&v2, &file("7", b"{}"), &served).unwrap();
    assert!(store.read(&v2, &mut out).unwrap());
    assert_eq!(out, b"{}");
    assert_eq!(store.size(&v2).unwrap(), Size::Known(2));
    assert_eq!(
        store.media_type(&v2).unwrap().as_deref(),
        Some("application/json")
    );
    let mut rest = Vec::new();
    assert!(store.read_from(&v2, 1, &mut rest).unwrap());
    assert_eq!(rest, b"}");
    // it is not the object whose key has no `/` at its end
    assert_eq!(store.size(&k("api/v2")).unwrap(), Size::Missing);
    // it is listed under its key as it is, with what is under it
    store
        .write(&k("api/v2/under"), &file("8", b"under"), &none)
        .unwrap();
    let under: Vec<String> = store
        .list(&v2.as_prefix())
        .unwrap()
        .into_iter()
        .map(|object| object.key.to_string())
        .collect();
    assert_eq!(under, ["api/v2/", "api/v2/under"]);
    assert!(store.list(&p("api/")).unwrap()[0].key.is_folder());
    // written on a condition, as any other
    let other = ObjectKey::folder("api/v3/").unwrap();
    assert_eq!(
        store
            .write_if(&other, &file("7", b"{}"), &When::Absent, &served)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store
            .write_if(&other, &file("9", b"[]"), &When::Absent, &served)
            .unwrap(),
        Wrote::Conflict
    );
    let mut out = Vec::new();
    let Got::Found(Some(tag)) = store.read_versioned(&other, None, &mut out).unwrap() else {
        panic!()
    };
    assert_eq!(out, b"{}");
    assert_eq!(
        store
            .write_if(&other, &file("9", b"[]"), &When::Is(tag), &served)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store.media_type(&other).unwrap().as_deref(),
        Some("application/json")
    );
    // copied to and from
    let copy = ObjectKey::folder("api/copy/").unwrap();
    assert!(store.copy(&other, &copy).unwrap());
    assert!(store.copy(&copy, &k("api/plain")).unwrap());
    let mut out = Vec::new();
    assert!(store.read(&k("api/plain"), &mut out).unwrap());
    assert_eq!(out, b"[]");
    assert_eq!(
        store.media_type(&copy).unwrap().as_deref(),
        Some("application/json")
    );
    for key in [&v2, &other, &copy, &k("api/v2/under"), &k("api/plain")] {
        store.delete(key).unwrap();
    }
    assert_eq!(store.size(&v2).unwrap(), Size::Missing);
    assert!(store.list(&p("api/")).unwrap().is_empty());

    // an object that is written in parts
    let big: Vec<u8> = (0..(70u32 << 20) + 17).map(|n| (n % 251) as u8).collect();
    store
        .write(
            &k("a/big"),
            &file("big", &big),
            &Meta::of("application/x-big"),
        )
        .unwrap();
    assert_eq!(
        store.size(&k("a/big")).unwrap(),
        Size::Known(big.len() as u64)
    );
    assert_eq!(
        store.media_type(&k("a/big")).unwrap().as_deref(),
        Some("application/x-big")
    );
    let mut back = Vec::new();
    assert!(store.read(&k("a/big"), &mut back).unwrap());
    assert!(back == big);
    let (there, rest) = from("a/big", (69 << 20) + 5);
    assert!(there && rest == big[(69 << 20) + 5..]);

    // an object that is written in parts is written on a condition as any
    // other is
    assert_eq!(
        store
            .write_if(&k("a/big"), &file("big", &big), &When::Absent, &none)
            .unwrap(),
        Wrote::Conflict
    );
    assert_eq!(
        store
            .write_if(&k("c/big"), &file("big", &big), &When::Absent, &text)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store.size(&k("c/big")).unwrap(),
        Size::Known(big.len() as u64)
    );
    assert_eq!(
        store.media_type(&k("c/big")).unwrap().as_deref(),
        Some("text/plain")
    );
    let Got::Found(Some(big_tag)) = store
        .read_versioned(&k("c/big"), None, &mut std::io::sink())
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        store
            .write_if(
                &k("c/big"),
                &file("big", &big),
                &When::Is(Tag("\"00000000000000000000000000000000-3\"".to_string())),
                &none
            )
            .unwrap(),
        Wrote::Conflict
    );
    std::fs::write(dir.path().join("bigger"), [&big[..], b"more"].concat()).unwrap();
    assert_eq!(
        store
            .write_if(
                &k("c/big"),
                &dir.path().join("bigger"),
                &When::Is(big_tag),
                &none
            )
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store.size(&k("c/big")).unwrap(),
        Size::Known(big.len() as u64 + 4)
    );
    store.delete(&k("c/big")).unwrap();

    let listed: Vec<(String, u64)> = store
        .list(&p(""))
        .unwrap()
        .into_iter()
        .map(|object| (object.key.to_string(), object.size))
        .collect();
    assert_eq!(
        listed,
        [
            ("a/big".to_string(), big.len() as u64),
            ("a/one".to_string(), 6),
            ("a/three".to_string(), 0),
            ("b/two".to_string(), 5)
        ]
    );
    assert_eq!(store.list(&p("b/")).unwrap().len(), 1);
    assert_eq!(store.list(&p("a/t")).unwrap().len(), 1);
    let written = store.list(&p("b/")).unwrap()[0].modified;
    assert!(written.elapsed().unwrap() < std::time::Duration::from_secs(3600));
    empty(&store);
}

/// The store a URL names is the one its own type makes.
#[test]
#[ignore = "reaches S3"]
fn a_bucket_is_opened_by_its_url() {
    let url = url("opened");
    let store = ostore::open(&url).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    store
        .write(&k("a/one"), &file, &Meta::of("text/plain"))
        .unwrap();
    let source = ostore::open_source(&url).unwrap();
    let mut out = Vec::new();
    assert!(source.read(&k("a/one"), &mut out).unwrap());
    assert_eq!(out, b"contents");
    assert_eq!(
        source.media_type(&k("a/one")).unwrap().as_deref(),
        Some("text/plain")
    );
    store.delete(&k("a/one")).unwrap();
    assert!(store.list(&p("")).unwrap().is_empty());
}

/// Writers of one object in a bucket at once, each with a store of its own
/// and on the condition that the object is as it was read. The bucket
/// refuses the write of one that read the object before another wrote it,
/// and that one does its work over: nothing any of them wrote is lost.
#[test]
#[ignore = "reaches S3"]
fn writers_in_a_bucket_at_once_lose_nothing() {
    let url = url("writers");
    let open = || S3Store::new(&url, S3Credentials::Ambient).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = k("a/count");
    let zero = dir.path().join("zero");
    std::fs::write(&zero, b"0").unwrap();
    assert_eq!(
        open()
            .write_if(&key, &zero, &When::Absent, &Meta::none())
            .unwrap(),
        Wrote::Written
    );

    std::thread::scope(|scope| {
        for writer in 0..4 {
            let (open, key, dir) = (&open, &key, dir.path());
            scope.spawn(move || {
                let store = open();
                let file = dir.join(format!("writer-{writer}"));
                for _ in 0..3 {
                    loop {
                        let mut out = Vec::new();
                        let Got::Found(Some(tag)) =
                            store.read_versioned(key, None, &mut out).unwrap()
                        else {
                            panic!()
                        };
                        let count: u64 = String::from_utf8(out).unwrap().parse().unwrap();
                        std::fs::write(&file, (count + 1).to_string()).unwrap();
                        let wrote = store
                            .write_if(key, &file, &When::Is(tag), &Meta::none())
                            .unwrap();
                        if wrote == Wrote::Written {
                            break;
                        }
                    }
                }
            });
        }
    });

    let store = open();
    let mut out = Vec::new();
    assert!(store.read(&key, &mut out).unwrap());
    assert_eq!(out, b"12");
    empty(&store);
}

/// Run on a machine with no credentials at all, which a test cannot make of
/// one that has them:
///
///     AWS_CONFIG_FILE=/dev/null AWS_SHARED_CREDENTIALS_FILE=/dev/null \
///     AWS_EC2_METADATA_DISABLED=true OSTORE_S3_ANONYMOUS=1 \
///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --test s3 -- --ignored anybody
#[test]
#[ignore = "reaches S3"]
fn without_credentials_a_bucket_is_read_as_anybody_may_and_not_written() {
    if std::env::var("OSTORE_S3_ANONYMOUS").is_err() {
        return;
    }
    let store = store("anybody");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    // what the bucket does not let anybody read is, to anybody, not there
    assert_eq!(store.size(&k("a/marker")).unwrap(), Size::Missing);
    assert_eq!(store.media_type(&k("a/marker")).unwrap(), None);
    let mut out = Vec::new();
    assert!(!store.read(&k("a/one"), &mut out).unwrap());
    assert!(!store.read_from(&k("a/one"), 3, &mut out).unwrap());
    assert_eq!(
        store.read_versioned(&k("a/one"), None, &mut out).unwrap(),
        Got::Missing
    );
    // and nothing is written
    assert_eq!(
        store
            .write(&k("a/one"), &file, &Meta::none())
            .unwrap_err()
            .code(),
        "no-credentials"
    );
    assert_eq!(
        store
            .write_if(&k("a/one"), &file, &When::Absent, &Meta::none())
            .unwrap_err()
            .code(),
        "no-credentials"
    );
    assert_eq!(
        store.copy(&k("a/one"), &k("a/two")).unwrap_err().code(),
        "no-credentials"
    );
    assert_eq!(
        store.delete(&k("a/one")).unwrap_err().code(),
        "no-credentials"
    );
}

/// A tag that S3 could not have given is one the object is not: nothing is
/// written on the condition that the object is it, and an object is not
/// taken to be unchanged because of it. `*` is what S3 reads as any object
/// at all, and no tag as no condition.
#[test]
#[ignore = "reaches S3"]
fn a_tag_the_bucket_could_not_have_given_is_one_the_object_is_not() {
    let store = store("tags");
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    std::fs::write(&first, b"first").unwrap();
    std::fs::write(&second, b"second").unwrap();
    store.write(&k("a/one"), &first, &Meta::none()).unwrap();

    for tag in [
        "",
        "*",
        "W/*",
        "etag",
        "\"unfinished",
        "\"a\"b\"",
        " ",
        "\"a b\"",
    ] {
        let tag = Tag(tag.to_string());
        for key in ["a/one", "a/none"] {
            assert_eq!(
                store
                    .write_if(&k(key), &second, &When::Is(tag.clone()), &Meta::none())
                    .unwrap(),
                Wrote::Conflict,
                "{tag:?} {key}"
            );
        }
        let mut out = Vec::new();
        let got = store
            .read_versioned(&k("a/one"), Some(&tag), &mut out)
            .unwrap();
        assert!(matches!(got, Got::Found(Some(_))), "{tag:?}: {got:?}");
        assert_eq!(out, b"first", "{tag:?}");
        assert_eq!(
            store
                .read_versioned(&k("a/none"), Some(&tag), &mut out)
                .unwrap(),
            Got::Missing,
            "{tag:?}"
        );
    }
    assert_eq!(store.size(&k("a/none")).unwrap(), Size::Missing);
    empty(&store);
}

/// Credentials that the machine says it has, and that cannot be loaded, are
/// an error: the store is not read as anybody may read it. Run with a
/// profile named that is not there:
///
///     AWS_PROFILE=ostore-no-such-profile AWS_CONFIG_FILE=/dev/null \
///     AWS_SHARED_CREDENTIALS_FILE=/dev/null AWS_EC2_METADATA_DISABLED=true \
///     OSTORE_S3_UNLOADABLE=1 \
///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --test s3 -- --ignored cannot_be_loaded
#[test]
#[ignore = "reaches S3"]
fn credentials_that_are_named_and_cannot_be_loaded_are_an_error() {
    if std::env::var("OSTORE_S3_UNLOADABLE").is_err() {
        return;
    }
    let error = S3Store::new(&url("unloadable"), S3Credentials::Ambient)
        .expect_err("the store is read as anybody may read it");
    assert_eq!(error.code(), "access-denied", "{error}");
    assert!(error.to_string().contains("AWS_PROFILE"), "{error}");
    let error = ostore::open(&url("unloadable")).err().unwrap();
    assert_eq!(error.code(), "access-denied", "{error}");
}
