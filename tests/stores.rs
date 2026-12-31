//! What every store does, as the two that are always there do it: one in a
//! directory and one in memory. And which store a URL names.

use ostore::{
    FsStore, Got, MemoryStore, Meta, ObjectKey, Prefix, Size, Source, Store, Tag, When, Wrote,
};
use std::path::Path;

/// A key of a store.
fn k(text: &str) -> ObjectKey {
    text.parse().unwrap()
}

/// How keys begin, to list them by.
fn p(text: &str) -> Prefix {
    text.parse().unwrap()
}

/// What every store does.
fn a_store(store: &impl Store, dir: &Path) {
    let file = |name: &str, contents: &str| {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let read = |key: &str, known: Option<&Tag>| {
        let mut out = Vec::new();
        let got = store.read_versioned(&k(key), known, &mut out).unwrap();
        (got, String::from_utf8(out).unwrap())
    };
    let none = Meta::none();

    assert_eq!(read("a/one", None), (Got::Missing, String::new()));
    assert_eq!(store.size(&k("a/one")).unwrap(), Size::Missing);
    store.delete(&k("a/one")).unwrap();

    // a plain write and a plain read, with no version
    store
        .write(&k("a/one"), &file("1", "first"), &none)
        .unwrap();
    let mut plain = Vec::new();
    assert!(store.read(&k("a/one"), &mut plain).unwrap());
    assert_eq!(plain, b"first");
    assert!(!store.read(&k("a/none"), &mut plain).unwrap());
    let (got, contents) = read("a/one", None);
    let Got::Found(Some(first)) = got else {
        panic!("{got:?}")
    };
    assert_eq!(contents, "first");
    assert_eq!(read("a/one", Some(&first)), (Got::Unchanged, String::new()));
    assert_eq!(store.size(&k("a/one")).unwrap(), Size::Known(5));

    // written only if it is absent, or as it was read
    assert_eq!(
        store
            .write_if(&k("a/one"), &file("2", "second"), &When::Absent, &none)
            .unwrap(),
        Wrote::Conflict
    );
    let stale = Tag("stale".to_string());
    assert_eq!(
        store
            .write_if(&k("a/one"), &file("2", "second"), &When::Is(stale), &none)
            .unwrap(),
        Wrote::Conflict
    );
    assert_eq!(read("a/one", None).1, "first");
    assert_eq!(
        store
            .write_if(
                &k("a/one"),
                &file("2", "second"),
                &When::Is(first.clone()),
                &none
            )
            .unwrap(),
        Wrote::Written
    );
    // which version it then is is read, and not said by the write
    let Got::Found(Some(second)) = read("a/one", None).0 else {
        panic!()
    };
    assert_ne!(first, second);
    assert_eq!(
        read("a/one", Some(&first)),
        (Got::Found(Some(second.clone())), "second".to_string())
    );
    assert_eq!(
        store
            .write_if(&k("a/one"), &file("3", "third"), &When::Is(first), &none)
            .unwrap(),
        Wrote::Conflict
    );
    assert!(
        store
            .write_if(&k("b/two"), &file("3", "third"), &When::Absent, &none)
            .unwrap()
            == Wrote::Written
    );
    assert_eq!(
        store
            .write_if(&k("b/two"), &file("3", "third"), &When::Absent, &none)
            .unwrap(),
        Wrote::Conflict
    );
    store.write(&k("a/three"), &file("4", ""), &none).unwrap();

    let listed = |prefix: &str| -> Vec<(String, u64)> {
        let objects = store.list(&p(prefix)).unwrap();
        objects
            .into_iter()
            .map(|object| (object.key.to_string(), object.size))
            .collect()
    };
    assert_eq!(
        listed(""),
        [
            ("a/one".to_string(), 6),
            ("a/three".to_string(), 0),
            ("b/two".to_string(), 5)
        ]
    );
    assert_eq!(listed("b/"), [("b/two".to_string(), 5)]);
    assert_eq!(listed("a/t"), [("a/three".to_string(), 0)]);
    assert!(listed("c/").is_empty());

    // an object from an offset to its end
    let from = |key: &str, offset: u64| {
        let mut out = Vec::new();
        let there = store.read_from(&k(key), offset, &mut out).unwrap();
        (there, String::from_utf8(out).unwrap())
    };
    assert_eq!(from("a/one", 0), (true, "second".to_string()));
    assert_eq!(from("a/one", 2), (true, "cond".to_string()));
    assert_eq!(from("a/one", 5), (true, "d".to_string()));
    // at its end and past it there is nothing of it, and it is there
    assert_eq!(from("a/one", 6), (true, String::new()));
    assert_eq!(from("a/one", 600), (true, String::new()));
    assert_eq!(from("a/one", u64::MAX), (true, String::new()));
    assert_eq!(from("a/three", 0), (true, String::new()));
    assert_eq!(from("a/three", 1), (true, String::new()));
    assert_eq!(from("a/none", 0), (false, String::new()));
    assert_eq!(from("a/none", 3), (false, String::new()));

    // a copy is made in the store, over whatever is there
    assert!(store.copy(&k("a/one"), &k("c/copy")).unwrap());
    assert_eq!(read("c/copy", None).1, "second");
    assert_eq!(read("a/one", None).1, "second");
    assert!(store.copy(&k("b/two"), &k("c/copy")).unwrap());
    assert_eq!(read("c/copy", None).1, "third");
    // of an object that is not there, there is none, and nothing changes
    assert!(!store.copy(&k("a/none"), &k("c/copy")).unwrap());
    assert!(!store.copy(&k("a/none"), &k("c/other")).unwrap());
    assert_eq!(read("c/copy", None).1, "third");
    assert_eq!(store.size(&k("c/other")).unwrap(), Size::Missing);
    // and an object copied to its own key is as it was
    assert!(store.copy(&k("a/one"), &k("a/one")).unwrap());
    assert!(!store.copy(&k("a/none"), &k("a/none")).unwrap());
    assert_eq!(read("a/one", Some(&second)).0, Got::Unchanged);
    // a copy is an object of its own
    store.delete(&k("b/two")).unwrap();
    assert_eq!(read("c/copy", None).1, "third");
    assert_eq!(
        listed(""),
        [
            ("a/one".to_string(), 6),
            ("a/three".to_string(), 0),
            ("c/copy".to_string(), 5)
        ]
    );

    // a media type is said of an object when it is written, and is none of
    // one that is not there
    store
        .write(
            &k("m/typed"),
            &file("5", "{}"),
            &Meta::of("application/json"),
        )
        .unwrap();
    assert_eq!(read("m/typed", None).1, "{}");
    assert_eq!(store.media_type(&k("m/none")).unwrap(), None);

    store.delete(&k("a/one")).unwrap();
    assert_eq!(read("a/one", Some(&second)).0, Got::Missing);
}

#[test]
fn a_store_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::new();
    a_store(&store, dir.path());

    // the media type an object was written with is kept, and a copy has it
    assert_eq!(
        store.media_type(&k("m/typed")).unwrap().as_deref(),
        Some("application/json")
    );
    assert_eq!(store.media_type(&k("a/three")).unwrap(), None);
    assert!(store.copy(&k("m/typed"), &k("m/copy")).unwrap());
    assert_eq!(
        store.media_type(&k("m/copy")).unwrap().as_deref(),
        Some("application/json")
    );
    // one that is written on a condition has one too, and one that is
    // written again has the one it was written with last
    let file = dir.path().join("typed");
    std::fs::write(&file, b"<p>").unwrap();
    assert_eq!(
        store
            .write_if(&k("m/page"), &file, &When::Absent, &Meta::of("text/html"))
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store.media_type(&k("m/page")).unwrap().as_deref(),
        Some("text/html")
    );
    store.write(&k("m/page"), &file, &Meta::none()).unwrap();
    assert_eq!(store.media_type(&k("m/page")).unwrap(), None);

    // how long an object may be kept is said when it is written, is kept
    // as it was said, and a copy has it
    assert_eq!(store.cache_control(&k("m/page")), None);
    assert_eq!(store.cache_control(&k("m/none")), None);
    let kept = Meta::of("text/html").cache_control("public, max-age=31536000, immutable");
    assert_eq!(kept.media_type.as_deref(), Some("text/html"));
    store.write(&k("m/page"), &file, &kept).unwrap();
    assert_eq!(
        store.cache_control(&k("m/page")).as_deref(),
        Some("public, max-age=31536000, immutable")
    );
    assert!(store.copy(&k("m/page"), &k("m/kept")).unwrap());
    assert_eq!(
        store.cache_control(&k("m/kept")).as_deref(),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(
        store.media_type(&k("m/kept")).unwrap().as_deref(),
        Some("text/html")
    );
    let asked = Meta::none().cache_control("no-cache");
    assert_eq!(asked.media_type, None);
    assert_eq!(
        store
            .write_if(&k("m/asked"), &file, &When::Absent, &asked)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(
        store.cache_control(&k("m/asked")).as_deref(),
        Some("no-cache")
    );
    // and one that is written again with none has none
    store.write(&k("m/page"), &file, &Meta::none()).unwrap();
    assert_eq!(store.cache_control(&k("m/page")), None);
    assert_eq!(Meta::none(), Meta::default());

    // What is said of an object besides, as names and their values, is
    // kept as it was said, and a copy has it.
    assert_eq!(store.metadata(&k("m/none")).unwrap(), None);
    assert!(store.metadata(&k("m/page")).unwrap().unwrap().is_empty());
    let said = Meta::of("application/json")
        .with("docker-content-digest", "sha256:0a1b")
        .with("built-by", "a b");
    assert_eq!(said.media_type.as_deref(), Some("application/json"));
    assert_eq!(said.cache_control, None);
    store.write(&k("m/said"), &file, &said).unwrap();
    let kept = store.metadata(&k("m/said")).unwrap().unwrap();
    assert_eq!(
        kept.iter().collect::<Vec<_>>(),
        [
            (&"built-by".to_string(), &"a b".to_string()),
            (
                &"docker-content-digest".to_string(),
                &"sha256:0a1b".to_string()
            )
        ]
    );
    assert!(store.copy(&k("m/said"), &k("m/said-too")).unwrap());
    assert_eq!(store.metadata(&k("m/said-too")).unwrap().unwrap(), kept);
    // what is said under a name twice is what was said last
    let again = Meta::none().with("a", "1").with("a", "2");
    assert_eq!(
        store
            .write_if(&k("m/again"), &file, &When::Absent, &again)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(store.metadata(&k("m/again")).unwrap().unwrap()["a"], "2");
    // an object that is written again has what was said of it last
    store.write(&k("m/said"), &file, &Meta::none()).unwrap();
    assert!(store.metadata(&k("m/said")).unwrap().unwrap().is_empty());
    assert_eq!(store.metadata(&k("m/said-too")).unwrap().unwrap(), kept);
    // and what no store keeps is refused, and nothing is written
    let wrong = Meta::none().with("Not-A-Name", "x");
    let error = store.write(&k("m/wrong"), &file, &wrong).unwrap_err();
    assert_eq!(error.code(), "invalid-metadata");
    assert_eq!(store.size(&k("m/wrong")).unwrap(), Size::Missing);
    let error = store.write(&k("m/said-too"), &file, &wrong).unwrap_err();
    assert_eq!(error.code(), "invalid-metadata");
    assert_eq!(store.metadata(&k("m/said-too")).unwrap().unwrap(), kept);
}

#[test]
fn a_store_in_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("not/there/yet");
    let store = FsStore::new(&root);
    a_store(&store, dir.path());
    // the lock a writer takes is not an object
    assert!(root.join("a/.lock").exists());
    // a file has no media type, and none is kept for one
    assert_eq!(store.media_type(&k("m/typed")).unwrap(), None);
    // nor is what else is said of it: an object has none, and where there
    // is no object there is none to have any
    let file = dir.path().join("said");
    std::fs::write(&file, b"said").unwrap();
    let said = Meta::none().with("docker-content-digest", "sha256:0a1b");
    store.write(&k("m/typed"), &file, &said).unwrap();
    assert!(store.metadata(&k("m/typed")).unwrap().unwrap().is_empty());
    assert_eq!(store.metadata(&k("m/none")).unwrap(), None);
    // what no store keeps is refused all the same
    let wrong = Meta::none().with("content_digest", "x");
    let error = store.write(&k("m/wrong"), &file, &wrong).unwrap_err();
    assert_eq!(error.code(), "invalid-metadata");
    assert_eq!(store.size(&k("m/wrong")).unwrap(), Size::Missing);
    assert_eq!(
        store.list(&p("m/")).unwrap().len(),
        1,
        "nothing is written beside an object"
    );
}

/// The version of an object in a directory is the SHA-512 of its contents,
/// written as it is here: these are the digests of the empty string and of
/// `abc`, from FIPS 180.
#[test]
fn the_version_of_a_file_is_the_digest_of_its_contents() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::new(dir.path().join("store"));
    let file = dir.path().join("file");
    let tag = |contents: &[u8]| {
        std::fs::write(&file, contents).unwrap();
        store.write(&k("object"), &file, &Meta::none()).unwrap();
        let mut out = Vec::new();
        match store.read_versioned(&k("object"), None, &mut out).unwrap() {
            Got::Found(Some(tag)) => tag.0,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        tag(b""),
        "sha512:cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
         47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
    );
    assert_eq!(
        tag(b"abc"),
        "sha512:ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
         2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );
}

/// An object that is named as a folder: its key ends in `/`.
fn folder(text: &str) -> ObjectKey {
    ObjectKey::folder(text).unwrap()
}

/// Memory holds an object that is named as a folder as it holds any other.
#[test]
fn an_object_named_as_a_folder_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::new();
    let file = dir.path().join("file");
    std::fs::write(&file, b"{}").unwrap();
    let json = Meta::of("application/json").cache_control("no-cache");
    let read = |key: &ObjectKey| {
        let mut out = Vec::new();
        store.read(key, &mut out).unwrap().then_some(out)
    };

    assert_eq!(read(&folder("v2/")), None);
    assert_eq!(store.size(&folder("v2/")).unwrap(), Size::Missing);
    store.write(&folder("v2/"), &file, &json).unwrap();
    assert_eq!(read(&folder("v2/")).unwrap(), b"{}");
    assert_eq!(store.size(&folder("v2/")).unwrap(), Size::Known(2));
    assert_eq!(
        store.media_type(&folder("v2/")).unwrap().as_deref(),
        Some("application/json")
    );
    assert_eq!(
        store.cache_control(&folder("v2/")).as_deref(),
        Some("no-cache")
    );
    let mut rest = Vec::new();
    assert!(store.read_from(&folder("v2/"), 1, &mut rest).unwrap());
    assert_eq!(rest, b"}");
    // it is not the object whose key has no / at its end, nor one under it
    assert_eq!(read(&k("v2")), None);
    std::fs::write(&file, b"under").unwrap();
    store.write(&k("v2/under"), &file, &Meta::none()).unwrap();
    store.write(&k("v2"), &file, &Meta::none()).unwrap();
    assert_eq!(read(&folder("v2/")).unwrap(), b"{}");

    // written on a condition, as any other
    assert_eq!(
        store
            .write_if(&folder("v2/"), &file, &When::Absent, &json)
            .unwrap(),
        Wrote::Conflict
    );
    assert_eq!(
        store
            .write_if(&folder("w/x/"), &file, &When::Absent, &json)
            .unwrap(),
        Wrote::Written
    );
    let mut out = Vec::new();
    let Got::Found(Some(tag)) = store
        .read_versioned(&folder("v2/"), None, &mut out)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        store
            .write_if(&folder("v2/"), &file, &When::Is(tag), &json)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(read(&folder("v2/")).unwrap(), b"under");

    // copied to and from, with what is said of it
    assert!(store.copy(&folder("v2/"), &folder("copy/")).unwrap());
    assert!(store.copy(&folder("v2/"), &k("plain")).unwrap());
    assert!(!store.copy(&folder("none/"), &k("plain")).unwrap());
    assert_eq!(read(&folder("copy/")).unwrap(), b"under");
    assert_eq!(
        store.media_type(&folder("copy/")).unwrap().as_deref(),
        Some("application/json")
    );

    // and listed under its key as it is
    let listed = |prefix: &str| -> Vec<String> {
        let objects = store.list(&p(prefix)).unwrap();
        objects.into_iter().map(|o| o.key.to_string()).collect()
    };
    assert_eq!(
        listed(""),
        ["copy/", "plain", "v2", "v2/", "v2/under", "w/x/"]
    );
    assert_eq!(listed("v2/"), ["v2/", "v2/under"]);
    // the prefix of a folder is the prefix of the same text
    assert_eq!(store.list(&folder("v2/").as_prefix()).unwrap().len(), 2);
    for object in store.list(&p("")).unwrap() {
        assert_eq!(object.key.is_folder(), object.key.ends_with('/'));
    }

    store.delete(&folder("v2/")).unwrap();
    assert_eq!(read(&folder("v2/")), None);
    assert_eq!(listed("v2"), ["v2", "v2/under"]);
    store.delete(&folder("v2/")).unwrap();
}

/// A directory cannot hold an object that is named as a folder: the name
/// is a directory's there. There is none to read, and writing one is said
/// to be what a directory cannot do.
#[test]
fn an_object_named_as_a_folder_is_not_held_in_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = FsStore::new(&root);
    let file = dir.path().join("file");
    std::fs::write(&file, b"{}").unwrap();
    let none = Meta::none();
    // with no directory of that name, and with one
    for round in 0..2 {
        let mut out = Vec::new();
        assert!(!store.read(&folder("v2/"), &mut out).unwrap());
        assert!(!store.read_from(&folder("v2/"), 1, &mut out).unwrap());
        assert_eq!(
            store
                .read_versioned(&folder("v2/"), None, &mut out)
                .unwrap(),
            Got::Missing
        );
        assert!(out.is_empty());
        assert_eq!(store.size(&folder("v2/")).unwrap(), Size::Missing);
        assert_eq!(store.media_type(&folder("v2/")).unwrap(), None);

        let error = store.write(&folder("v2/"), &file, &none).unwrap_err();
        assert_eq!(error.code(), "unsupported", "{error}");
        assert!(error.to_string().contains("folder"), "{error}");
        assert!(error.to_string().contains("v2"), "{error}");
        for when in [When::Absent, When::Is(Tag("stale".to_string()))] {
            let error = store
                .write_if(&folder("v2/"), &file, &when, &none)
                .unwrap_err();
            assert_eq!(error.code(), "unsupported", "{error}");
        }
        // a copy to one is not made, whether or not there is what to copy
        for from in [k("a/one"), k("a/none"), folder("w/")] {
            let error = store.copy(&from, &folder("v2/")).unwrap_err();
            assert_eq!(error.code(), "unsupported", "{from}: {error}");
        }
        // and of one there is none to copy
        assert!(!store.copy(&folder("v2/"), &k("a/copy")).unwrap());
        assert_eq!(store.size(&k("a/copy")).unwrap(), Size::Missing);
        store.delete(&folder("v2/")).unwrap();

        if round == 0 {
            // nothing was made for what was refused
            assert!(!root.join("v2").exists());
            store.write(&k("a/one"), &file, &none).unwrap();
            store.write(&k("v2/under"), &file, &none).unwrap();
        }
    }
    // the directory of that name, and what is in it, is as it was
    let listed: Vec<String> = store
        .list(&folder("v2/").as_prefix())
        .unwrap()
        .into_iter()
        .map(|object| object.key.to_string())
        .collect();
    assert_eq!(listed, ["v2/under"]);
    assert_eq!(store.list(&p("")).unwrap().len(), 2);
}

#[test]
fn a_url_names_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();

    // a directory, by its path or as a file URL
    let path = root.display().to_string();
    let store = ostore::open(&path).unwrap();
    store.write(&k("a/one"), &file, &Meta::none()).unwrap();
    for url in [
        path.clone(),
        format!("file://{path}"),
        format!("file://localhost{path}"),
        format!("file://{path}/"),
    ] {
        let mut out = Vec::new();
        assert!(
            ostore::open(&url)
                .unwrap()
                .read(&k("a/one"), &mut out)
                .unwrap(),
            "{url}"
        );
        assert_eq!(out, b"contents", "{url}");
        let mut out = Vec::new();
        assert!(
            ostore::open_source(&url)
                .unwrap()
                .read(&k("a/one"), &mut out)
                .unwrap(),
            "{url}"
        );
        assert_eq!(out, b"contents", "{url}");
    }

    // what is no store at all
    for url in [
        "",
        "file://",
        "file://localhost",
        "file://other.example/srv/objects",
        "file://relative/path",
        "file://user:SECRET@localhost/srv/objects",
        "file:///srv/objects?x=1",
        "file:///srv/objects#x",
        "file:///srv/a b",
        "ftp://host/path",
        "gcs://bucket/path",
        "azure://account/container/path",
        "ops://host/path",
    ] {
        for error in [
            ostore::open(url).err().unwrap(),
            ostore::open_source(url).err().unwrap(),
        ] {
            assert_eq!(error.code(), "invalid-store", "{url}: {error}");
            assert!(!error.to_string().contains("SECRET"), "{error}");
        }
    }

    // what is read over HTTPS is not written
    for url in [
        "https://hub.example/objects",
        "http://localhost:8080/objects",
    ] {
        let error = ostore::open(url).err().unwrap();
        assert_eq!(error.code(), "invalid-store", "{url}");
        assert!(error.to_string().contains("source"), "{error}");
    }
    let error = ostore::open("https://user:SECRET@hub.example/objects")
        .err()
        .unwrap();
    assert!(!error.to_string().contains("SECRET"), "{error}");
}

/// A store of a kind this build was made without is refused, and the error
/// names the feature that has it.
#[test]
fn a_store_that_was_not_built_in_names_its_feature() {
    let lacking = |url: &str, feature: &str| {
        for error in [ostore::open(url).err(), ostore::open_source(url).err()] {
            let error = error.unwrap_or_else(|| panic!("{url} was opened"));
            assert_eq!(error.code(), "invalid-store", "{url}");
            let said = error.to_string();
            assert!(said.contains(&format!("`{feature}` feature")), "{said}");
            assert!(!said.contains("SECRET"), "{said}");
        }
    };
    if cfg!(not(feature = "s3")) {
        lacking("s3://bucket/path", "s3");
    }
    if cfg!(not(feature = "gcs")) {
        lacking("gs://bucket/path", "gcs");
    }
    if cfg!(not(feature = "azure")) {
        lacking("az://account/container/path", "azure");
    }
    if cfg!(not(feature = "https")) {
        let error = ostore::open_source("https://hub.example/objects")
            .err()
            .unwrap();
        assert_eq!(error.code(), "invalid-store");
        let said = error.to_string();
        assert!(said.contains("`https` feature"), "{said}");
    }
    // A URL that names no store is refused for that, whatever was built
    // in, and a user that is in it is not said back.
    for url in [
        "s3://KEY:SECRET@bucket/path",
        "gs://KEY:SECRET@bucket/path",
        "az://KEY:SECRET@account/container/path",
        "https://user:SECRET@hub.example/objects",
    ] {
        for error in [ostore::open(url).err(), ostore::open_source(url).err()] {
            let error = error.unwrap_or_else(|| panic!("{url} was opened"));
            assert_eq!(error.code(), "invalid-store", "{url}");
            assert!(!error.to_string().contains("SECRET"), "{error}");
            assert!(!error.to_string().contains("feature"), "{error}");
        }
    }
}

/// With a kind of store built in, a URL of that kind that it does not take
/// is refused by it, as it is when the store is made by its own type.
#[test]
fn a_url_a_store_does_not_take_is_refused() {
    let mut urls: Vec<&str> = Vec::new();
    if cfg!(feature = "s3") {
        urls.extend(["s3://", "s3://bucket/a?b", "s3://KEY:SECRET@bucket/a"]);
    }
    if cfg!(feature = "gcs") {
        urls.extend(["gs://", "gs://bucket/a#b", "gs://KEY:SECRET@bucket/a"]);
    }
    if cfg!(feature = "azure") {
        urls.extend(["az://", "az://account", "az://Not.An.Account/container"]);
    }
    if cfg!(feature = "https") {
        let error = ostore::open_source("http://hub.example/objects")
            .err()
            .unwrap();
        assert_eq!(error.code(), "invalid-store");
        ostore::open_source("https://hub.example/objects").unwrap();
        ostore::open_source("http://localhost:8080/objects").unwrap();
    }
    for url in urls {
        for error in [
            ostore::open(url).err().unwrap(),
            ostore::open_source(url).err().unwrap(),
        ] {
            assert_eq!(error.code(), "invalid-store", "{url}: {error}");
            assert!(!error.to_string().contains("SECRET"), "{error}");
        }
    }
}

#[test]
fn an_error_has_a_code_and_says_what_it_was_at() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsStore::new(dir.path().join("store"));
    let missing = dir.path().join("no-such-file");
    let error = store
        .write(&k("a/one"), &missing, &Meta::none())
        .unwrap_err();
    assert_eq!(error.code(), "io");
    assert!(error.to_string().contains("no-such-file"), "{error}");
    let error = MemoryStore::new()
        .write(&k("a/one"), &missing, &Meta::none())
        .unwrap_err();
    assert_eq!(error.code(), "io");
    assert!(error.to_string().contains("no-such-file"), "{error}");

    let error = ObjectKey::new("a//b").unwrap_err();
    assert_eq!(error.code(), "invalid-key");
    assert_eq!(error.to_string(), "\"a//b\" is not a valid object key");
    let error = Prefix::new("../a").unwrap_err();
    assert_eq!(error.code(), "invalid-key");
    assert_eq!(error.to_string(), "\"../a\" is not a valid key prefix");
    let error = ostore::open("ftp://host/path").err().unwrap();
    assert!(error.to_string().starts_with("invalid store: "), "{error}");
}

/// Writers of one object in a directory at once, each on the condition that
/// it is as it was read: every write that is said to be written is one that
/// no other was written over.
#[test]
fn writers_in_a_directory_at_once_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let key = k("a/count");
    let zero = dir.path().join("zero");
    std::fs::write(&zero, b"0").unwrap();
    FsStore::new(&root)
        .write(&key, &zero, &Meta::none())
        .unwrap();

    std::thread::scope(|scope| {
        for writer in 0..4 {
            let (root, key, dir) = (&root, &key, dir.path());
            scope.spawn(move || {
                let store = FsStore::new(root);
                let file = dir.join(format!("writer-{writer}"));
                for _ in 0..25 {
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

    let mut out = Vec::new();
    assert!(FsStore::new(&root).read(&key, &mut out).unwrap());
    assert_eq!(out, b"100");
}

/// A prefix that is under what is a file names no objects: a directory
/// answers as a bucket does, with nothing. And what is asked of a key that
/// is under a file is that there is none.
#[test]
fn under_what_is_a_file_there_is_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let memory = MemoryStore::new();
    let directory = FsStore::new(dir.path().join("store"));
    let stores: [&dyn Store; 2] = [&memory, &directory];
    for store in stores {
        store.write(&k("a/one"), &file, &Meta::none()).unwrap();
        for prefix in ["a/one/", "a/one/two", "a/one/two/", "a/one/two/three"] {
            assert!(store.list(&p(prefix)).unwrap().is_empty(), "{prefix}");
        }
        assert_eq!(store.list(&p("a/one")).unwrap().len(), 1);
        let under = k("a/one/two");
        let mut out = Vec::new();
        assert!(!store.read(&under, &mut out).unwrap());
        assert!(!store.read_from(&under, 1, &mut out).unwrap());
        assert_eq!(
            store.read_versioned(&under, None, &mut out).unwrap(),
            Got::Missing
        );
        assert_eq!(store.size(&under).unwrap(), Size::Missing);
        assert_eq!(store.media_type(&under).unwrap(), None);
        assert_eq!(store.metadata(&under).unwrap(), None);
        assert!(!store.copy(&under, &k("b/copy")).unwrap());
        store.delete(&under).unwrap();
        assert!(out.is_empty());
    }
}

/// What a directory keeps for itself: `.lock`, the file its writers lock,
/// and the names that begin `.ostore-`, as the file an object is written to
/// before it takes its name. They are never objects, and no object is under
/// such a name in a directory.
#[test]
fn what_a_directory_keeps_for_itself_is_no_object() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = FsStore::new(&root);
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let none = Meta::none();
    store.write(&k("a/one"), &file, &none).unwrap();
    assert_eq!(
        store
            .write_if(&k("a/two"), &file, &When::Absent, &none)
            .unwrap(),
        Wrote::Written
    );
    // the file that writers lock is `.lock`, as it always was
    assert!(root.join("a/.lock").is_file());
    assert!(!root.join("a/.ostore-lock").exists());

    // what a writer that was stopped left
    std::fs::write(root.join("a/.ostore-tmp-Ab12Cd"), b"half").unwrap();
    std::fs::create_dir_all(root.join(".ostore-kept/b")).unwrap();
    std::fs::write(root.join(".ostore-kept/b/c"), b"kept").unwrap();
    let listed: Vec<String> = store
        .list(&p(""))
        .unwrap()
        .into_iter()
        .map(|object| object.key.to_string())
        .collect();
    assert_eq!(listed, ["a/one", "a/two"]);
    assert!(store.list(&p("a/.")).unwrap().is_empty());
    assert!(store.list(&p(".ostore-kept/")).unwrap().is_empty());

    // such a name is a key, which a bucket takes, and a directory does not
    for key in [
        "a/.ostore-lock",
        "a/.ostore-tmp-Ab12Cd",
        ".ostore-kept/b/c",
        "a/.ostore-/b",
        "a/.lock",
        ".lock/b",
    ] {
        let key = k(key);
        let mut out = Vec::new();
        assert!(!store.read(&key, &mut out).unwrap(), "{key}");
        assert!(!store.read_from(&key, 1, &mut out).unwrap(), "{key}");
        assert_eq!(
            store.read_versioned(&key, None, &mut out).unwrap(),
            Got::Missing,
            "{key}"
        );
        assert!(out.is_empty(), "{key}");
        assert_eq!(store.size(&key).unwrap(), Size::Missing, "{key}");
        assert_eq!(store.metadata(&key).unwrap(), None, "{key}");
        let error = store.write(&key, &file, &none).unwrap_err();
        assert_eq!(error.code(), "unsupported", "{key}: {error}");
        let error = store
            .write_if(&key, &file, &When::Absent, &none)
            .unwrap_err();
        assert_eq!(error.code(), "unsupported", "{key}: {error}");
        let error = store.copy(&k("a/one"), &key).unwrap_err();
        assert_eq!(error.code(), "unsupported", "{key}: {error}");
        assert!(!store.copy(&key, &k("a/copy")).unwrap(), "{key}");
        // and deleting one deletes nothing of the directory's own
        store.delete(&key).unwrap();
    }
    assert!(root.join("a/.ostore-tmp-Ab12Cd").is_file());
    assert!(root.join(".ostore-kept/b/c").is_file());
    assert!(root.join("a/.lock").is_file());
    // a name that only looks like them is an object's
    for key in ["a/.ostore", "a/x.ostore-lock", "a/.locked", "a/.lock.json"] {
        store.write(&k(key), &file, &none).unwrap();
        assert_eq!(store.size(&k(key)).unwrap(), Size::Known(8), "{key}");
    }
    assert_eq!(store.list(&p("")).unwrap().len(), 6);
    // memory holds what a bucket holds
    let memory = MemoryStore::new();
    memory.write(&k("a/.ostore-lock"), &file, &none).unwrap();
    memory.write(&k("a/.lock"), &file, &none).unwrap();
    assert_eq!(memory.list(&p("")).unwrap().len(), 2);
}

/// A listing of a directory while objects are written to it and deleted
/// from it has objects alone, and is no error: not the file an object is
/// written to before it takes its name, and not a file that has gone
/// between being found and being looked at.
#[test]
fn a_listing_while_a_directory_is_written_has_objects_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let file = dir.path().join("file");
    std::fs::write(&file, vec![7u8; 64 << 10]).unwrap();
    FsStore::new(&root)
        .write(&k("a/kept"), &file, &Meta::none())
        .unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for writer in 0..3 {
            let (root, file, done) = (&root, &file, &done);
            scope.spawn(move || {
                let store = FsStore::new(root);
                let key = k(&format!("a/w{writer}"));
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    store.write(&key, file, &Meta::none()).unwrap();
                    store
                        .write_if(&key, file, &When::Absent, &Meta::none())
                        .unwrap();
                    store.delete(&key).unwrap();
                }
            });
        }
        // what went wrong is kept until the writers are stopped: one that
        // is left running is never done
        let store = FsStore::new(&root);
        let mut wrong = Vec::new();
        for _ in 0..400 {
            match store.list(&p("")) {
                Err(error) => wrong.push(error.to_string()),
                Ok(listed) => {
                    for object in &listed {
                        let key = object.key.as_str();
                        if !matches!(key, "a/kept" | "a/w0" | "a/w1" | "a/w2") {
                            wrong.push(format!("{key} is no object"));
                        }
                    }
                    if !listed.iter().any(|object| object.key == "a/kept") {
                        wrong.push("a/kept was not listed".to_string());
                    }
                }
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        wrong.sort();
        wrong.dedup_by_key(|said| said.split(": ").last().map(str::to_string));
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// An empty media type is none, and an empty `Cache-Control` is none.
#[test]
fn an_empty_media_type_or_cache_control_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let store = MemoryStore::new();
    let empty = Meta::of("").cache_control("");
    store.write(&k("a/one"), &file, &empty).unwrap();
    assert_eq!(store.media_type(&k("a/one")).unwrap(), None);
    assert_eq!(store.cache_control(&k("a/one")), None);
    assert_eq!(
        store
            .write_if(&k("a/two"), &file, &When::Absent, &empty)
            .unwrap(),
        Wrote::Written
    );
    assert_eq!(store.media_type(&k("a/two")).unwrap(), None);
    assert_eq!(store.cache_control(&k("a/two")), None);
    assert!(store.copy(&k("a/one"), &k("a/copy")).unwrap());
    assert_eq!(store.media_type(&k("a/copy")).unwrap(), None);
    assert_eq!(store.cache_control(&k("a/copy")), None);
}

/// A writer that holds the lock of a directory as writers always have, by
/// locking the file `.lock` in it, keeps a write on a condition out until
/// it lets the lock go: writers of an earlier version and of this one do
/// not write over each other.
#[test]
fn a_writer_that_holds_the_lock_keeps_a_conditional_write_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    std::fs::create_dir_all(root.join("a")).unwrap();

    // the lock, taken as it was before a store had this name for it
    let at = root.join("a/.lock");
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&at)
        .unwrap();
    lock.lock().unwrap();

    let wrote = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        let (root, file, wrote) = (&root, &file, &wrote);
        scope.spawn(move || {
            let store = FsStore::new(root);
            let did = store.write_if(&k("a/one"), file, &When::Absent, &Meta::none());
            *wrote.lock().unwrap() = Some(did.map_err(|error| error.to_string()));
        });
        // while the lock is held, nothing is written and nothing is answered
        std::thread::sleep(std::time::Duration::from_millis(400));
        let early = wrote.lock().unwrap().take();
        let there = root.join("a/one").exists();
        lock.unlock().unwrap();
        assert_eq!(early, None, "a write was answered while the lock was held");
        assert!(!there, "an object was written while the lock was held");
    });
    // and once it is let go, the write is made
    assert_eq!(wrote.lock().unwrap().take(), Some(Ok(Wrote::Written)));
    let store = FsStore::new(&root);
    assert_eq!(store.size(&k("a/one")).unwrap(), Size::Known(8));
    // the file that is locked is left where it was, and is no object
    assert!(at.is_file());
    assert_eq!(store.list(&p("")).unwrap().len(), 1);
    // a write on no condition takes no lock, and is not kept out
    let lock = std::fs::File::options().write(true).open(&at).unwrap();
    lock.lock().unwrap();
    store.write(&k("a/two"), &file, &Meta::none()).unwrap();
    lock.unlock().unwrap();
}

/// What is a directory is no object: with `a/b` written, there is none
/// under `a`, as there is none in a bucket. And nothing of the directory is
/// deleted for it.
#[test]
fn what_is_a_directory_is_no_object() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let memory = MemoryStore::new();
    let root = dir.path().join("store");
    let directory = FsStore::new(&root);
    let stores: [&dyn Store; 2] = [&memory, &directory];
    for store in stores {
        store.write(&k("a/b"), &file, &Meta::none()).unwrap();
        store.write(&k("c/d/e"), &file, &Meta::none()).unwrap();
        for key in ["a", "c", "c/d"] {
            let key = k(key);
            let mut out = Vec::new();
            assert!(!store.read(&key, &mut out).unwrap(), "{key}");
            assert!(!store.read_from(&key, 1, &mut out).unwrap(), "{key}");
            assert_eq!(
                store.read_versioned(&key, None, &mut out).unwrap(),
                Got::Missing,
                "{key}"
            );
            let known = Tag("stale".to_string());
            assert_eq!(
                store.read_versioned(&key, Some(&known), &mut out).unwrap(),
                Got::Missing,
                "{key}"
            );
            assert!(out.is_empty(), "{key}");
            assert_eq!(store.size(&key).unwrap(), Size::Missing, "{key}");
            assert_eq!(store.media_type(&key).unwrap(), None, "{key}");
            assert_eq!(store.metadata(&key).unwrap(), None, "{key}");
            assert!(!store.copy(&key, &k("z/copy")).unwrap(), "{key}");
            assert_eq!(store.size(&k("z/copy")).unwrap(), Size::Missing);
            // deleting it is no error, and deletes nothing
            store.delete(&key).unwrap();
        }
        assert_eq!(store.list(&p("")).unwrap().len(), 2);
        assert_eq!(store.size(&k("a/b")).unwrap(), Size::Known(8));
    }
    // a directory that has nothing in it is not deleted either
    std::fs::create_dir_all(root.join("empty")).unwrap();
    directory.delete(&k("empty")).unwrap();
    assert!(root.join("empty").is_dir());
    assert!(root.join("a").is_dir() && root.join("c/d").is_dir());

    // A directory cannot hold both `a` and `a/b`, which a bucket can:
    // writing an object where a directory is is an error, whatever the
    // condition, and nothing is changed.
    memory.write(&k("a"), &file, &Meta::none()).unwrap();
    for key in ["a", "c/d", "empty"] {
        let key = k(key);
        let error = directory.write(&key, &file, &Meta::none()).unwrap_err();
        assert_eq!(error.code(), "io", "{key}: {error}");
        assert!(error.to_string().contains("directory"), "{error}");
        for when in [When::Absent, When::Is(Tag("stale".to_string()))] {
            let error = directory
                .write_if(&key, &file, &when, &Meta::none())
                .unwrap_err();
            assert_eq!(error.code(), "io", "{key}: {error}");
        }
        let error = directory.copy(&k("a/b"), &key).unwrap_err();
        assert_eq!(error.code(), "io", "{key}: {error}");
        // and of what is not there, there is no copy to refuse
        assert!(!directory.copy(&k("a/none"), &key).unwrap(), "{key}");
    }
    assert_eq!(directory.list(&p("")).unwrap().len(), 2);
    assert!(root.join("empty").is_dir());
}
