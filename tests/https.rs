//! A store read over HTTP, from a server on this machine that serves a
//! store.

#![cfg(feature = "https")]

use ostore::{Got, HttpAuth, HttpSource, MemoryStore, Meta, ObjectKey, Size, Source, Store, Tag};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

/// How the server answers.
#[derive(Clone, Default)]
struct Rules {
    /// The `Authorization` header a request must have.
    auth: Option<String>,
    /// Answer 403 and not 404 for what is not there, as a bucket does.
    forbidden_when_missing: bool,
    /// Send no `ETag`.
    no_tags: bool,
    /// Give no part of an object: all of it, whatever part is asked for.
    no_parts: bool,
    /// Give another part of an object than the one that is asked for.
    wrong_parts: bool,
    /// Where the path of each request is put, as it was sent.
    asked: Option<Arc<Mutex<Vec<String>>>>,
    /// What the header of a name of metadata begins with, as the bucket
    /// behind the server has it: none sends none.
    metadata: Option<&'static str>,
}

/// What `path` names: each `%` and two hexadecimal digits as the byte they
/// are, and everything else as it is. A `+` is a `+`.
fn decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let (mut out, mut at) = (Vec::new(), 0);
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let digits = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap();
                out.push(u8::from_str_radix(digits, 16).unwrap());
                at += 3;
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// A key of a store.
fn k(text: &str) -> ObjectKey {
    text.parse().unwrap()
}

/// Serve `store` at a port of this machine, and return the URL of its root.
fn serve(store: Arc<MemoryStore>, rules: Rules) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (store, rules) = (store.clone(), rules.clone());
            thread::spawn(move || answer(stream, &store, &rules));
        }
    });
    format!("http://127.0.0.1:{port}/objects/a")
}

fn answer(stream: TcpStream, store: &MemoryStore, rules: &Rules) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let (method, path) = (
            parts.next().unwrap().to_string(),
            parts.next().unwrap().to_string(),
        );
        let (mut auth, mut known, mut from) = (None, None, None);
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            match name.to_ascii_lowercase().as_str() {
                "authorization" => auth = Some(value.trim().to_string()),
                "if-none-match" => known = Some(Tag(value.trim().trim_matches('"').to_string())),
                // `bytes=5-`, which is all that is asked for here
                "range" => {
                    let asked = value.trim().strip_prefix("bytes=").unwrap();
                    from = Some(asked.strip_suffix('-').unwrap().parse::<usize>().unwrap());
                }
                _ => {}
            }
        }
        let mut reply = |status: &str, tag: Option<&str>, more: &str, body: &[u8]| {
            let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
            if let Some(tag) = tag.filter(|_| !rules.no_tags) {
                head.push_str(&format!("ETag: \"{tag}\"\r\n"));
            }
            head.push_str(more);
            head.push_str("\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            if method != "HEAD" {
                stream.write_all(body).unwrap();
            }
            stream.flush().unwrap();
        };
        if rules.auth.is_some() && auth != rules.auth {
            let status = if auth.is_some() {
                "403 Forbidden"
            } else {
                "401 Unauthorized"
            };
            reply(status, None, "", b"");
            continue;
        }
        let Some(key) = path.strip_prefix("/objects/a/") else {
            reply("404 Not Found", None, "", b"");
            continue;
        };
        if let Some(asked) = &rules.asked {
            asked.lock().unwrap().push(key.to_string());
        }
        // A path that is taken apart as a URL is, at its `?`, names what is
        // before it: a server does no other.
        let key = &decoded(key.split(['?', '#']).next().unwrap());
        let mut kind = match store.media_type(&k(key)).unwrap() {
            Some(kind) => format!("Content-Type: {kind}\r\n"),
            None => String::new(),
        };
        if let Some(begins) = rules.metadata {
            for (name, value) in store.metadata(&k(key)).unwrap().unwrap_or_default() {
                // Blob Storage has no `-` in a name
                let name = match begins {
                    "x-ms-meta-" => name.replace('-', "_"),
                    _ => name,
                };
                kind.push_str(&format!("{begins}{name}: {value}\r\n"));
            }
        }
        let mut body = Vec::new();
        match store
            .read_versioned(&k(key), known.as_ref(), &mut body)
            .unwrap()
        {
            Got::Missing if rules.forbidden_when_missing => reply("403 Forbidden", None, "", b""),
            Got::Missing => reply("404 Not Found", None, "", b""),
            Got::Unchanged => reply(
                "304 Not Modified",
                known.as_ref().map(|tag| tag.0.as_str()),
                "",
                b"",
            ),
            Got::Found(tag) => {
                let tag = tag.as_ref().map(|tag| tag.0.as_str());
                match from.filter(|_| !rules.no_parts) {
                    None => reply("200 OK", tag, &kind, &body),
                    Some(from) if from >= body.len() => {
                        let more = format!("Content-Range: bytes */{}\r\n", body.len());
                        reply("416 Range Not Satisfiable", tag, &more, b"");
                    }
                    Some(from) => {
                        // a server that gives the wrong part gives one that
                        // begins a byte early
                        let from = from - usize::from(rules.wrong_parts);
                        let more = format!(
                            "{kind}Content-Range: bytes {from}-{}/{}\r\n",
                            body.len() - 1,
                            body.len()
                        );
                        reply("206 Partial Content", tag, &more, &body[from..]);
                    }
                }
            }
        }
    }
}

fn store_with(objects: &[(&str, &[u8])]) -> Arc<MemoryStore> {
    let store = Arc::new(MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    for (key, bytes) in objects {
        let path = dir.path().join("object");
        std::fs::write(&path, bytes).unwrap();
        store.write(&k(key), &path, &Meta::none()).unwrap();
    }
    store
}

fn read(source: &HttpSource, key: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    source.read(&k(key), &mut out).unwrap().then_some(out)
}

#[test]
fn objects_are_read_and_only_when_they_have_changed() {
    let big = vec![7u8; 3 << 20];
    let store = store_with(&[(".empty", b""), ("a/index.json", b"first"), ("a/big", &big)]);
    let source = HttpSource::new(&serve(store.clone(), Rules::default()), HttpAuth::None).unwrap();

    assert_eq!(read(&source, "a/index.json").unwrap(), b"first");
    assert_eq!(read(&source, "a/big").unwrap(), big);
    assert_eq!(read(&source, "a/none"), None);
    assert_eq!(source.size(&k(".empty")).unwrap(), Size::Known(0));
    assert_eq!(source.size(&k("a/big")).unwrap(), Size::Known(3 << 20));
    assert_eq!(source.size(&k("a/none")).unwrap(), Size::Missing);

    let mut out = Vec::new();
    let Got::Found(Some(tag)) = source
        .read_versioned(&k("a/index.json"), None, &mut out)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(out, b"first");
    let mut again = Vec::new();
    let got = source
        .read_versioned(&k("a/index.json"), Some(&tag), &mut again)
        .unwrap();
    assert_eq!((got, again.len()), (Got::Unchanged, 0));

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("second"), b"second").unwrap();
    store
        .write(
            &k("a/index.json"),
            &dir.path().join("second"),
            &Meta::none(),
        )
        .unwrap();
    let mut changed = Vec::new();
    let got = source
        .read_versioned(&k("a/index.json"), Some(&tag), &mut changed)
        .unwrap();
    assert!(matches!(got, Got::Found(Some(new)) if new != tag));
    assert_eq!(changed, b"second");
    assert_eq!(
        source
            .read_versioned(&k("a/none"), Some(&tag), &mut changed)
            .unwrap(),
        Got::Missing
    );
}

#[test]
fn a_server_without_tags_is_read_each_time() {
    let store = store_with(&[("a/index.json", b"first")]);
    let rules = Rules {
        no_tags: true,
        ..Rules::default()
    };
    let source = HttpSource::new(&serve(store, rules), HttpAuth::None).unwrap();
    let mut out = Vec::new();
    let got = source
        .read_versioned(&k("a/index.json"), None, &mut out)
        .unwrap();
    assert_eq!(got, Got::Found(None));
}

#[test]
fn a_reader_says_who_it_is() {
    let store = store_with(&[(".empty", b""), ("a/one", b"one")]);
    // "reader:secret"
    let rules = Rules {
        auth: Some("Basic cmVhZGVyOnNlY3JldA==".to_string()),
        ..Rules::default()
    };
    let url = serve(store.clone(), rules);
    let basic = |password: &str| HttpAuth::Basic {
        username: "reader".to_string(),
        password: password.to_string(),
    };
    let source = HttpSource::new(&url, basic("secret")).unwrap();
    assert_eq!(read(&source, "a/one").unwrap(), b"one");
    assert_eq!(read(&source, "a/none"), None);

    let mut out = Vec::new();
    let wrong = HttpSource::new(&url, basic("guess")).unwrap();
    assert_eq!(
        wrong.read(&k("a/one"), &mut out).unwrap_err().code(),
        "access-denied"
    );
    let nobody = HttpSource::new(&url, HttpAuth::None).unwrap();
    assert_eq!(
        nobody.read(&k("a/one"), &mut out).unwrap_err().code(),
        "access-denied"
    );
    assert_eq!(
        nobody.size(&k(".empty")).unwrap_err().code(),
        "access-denied"
    );

    let rules = Rules {
        auth: Some("Bearer t0ken".to_string()),
        ..Rules::default()
    };
    let source =
        HttpSource::new(&serve(store, rules), HttpAuth::Bearer("t0ken".to_string())).unwrap();
    assert_eq!(read(&source, "a/one").unwrap(), b"one");

    // a secret is not written out
    let shown = format!(
        "{:?} {:?}",
        basic("secret"),
        HttpAuth::Bearer("t0ken".to_string())
    );
    assert!(
        !shown.contains("secret") && !shown.contains("t0ken"),
        "{shown}"
    );
}

#[test]
fn what_a_bucket_forbids_is_not_there() {
    let store = store_with(&[("a/one", b"one")]);
    let rules = Rules {
        forbidden_when_missing: true,
        ..Rules::default()
    };
    let url = serve(store, rules);
    let source = HttpSource::new(&url, HttpAuth::None).unwrap();
    assert_eq!(read(&source, "a/none"), None);
    assert_eq!(source.size(&k("a/none")).unwrap(), Size::Missing);
    // to a reader that said who it is, forbidden is forbidden
    let named = HttpSource::new(&url, HttpAuth::Bearer("t".to_string())).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        named.read(&k("a/none"), &mut out).unwrap_err().code(),
        "access-denied"
    );
}

/// An object from an offset to its end.
fn from(source: &HttpSource, key: &str, offset: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    source
        .read_from(&k(key), offset, &mut out)
        .unwrap()
        .then_some(out)
}

#[test]
fn an_object_is_read_from_an_offset() {
    let big: Vec<u8> = (0..3u32 << 20).map(|n| (n % 251) as u8).collect();
    let store = store_with(&[(".empty", b""), ("a/one", b"0123456789"), ("a/big", &big)]);
    let rules = [
        Rules::default(),
        // a server that gives no part gives the whole, and what is before
        // the offset is left out
        Rules {
            no_parts: true,
            ..Rules::default()
        },
    ];
    for rules in rules {
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        assert_eq!(from(&source, "a/one", 0).unwrap(), b"0123456789");
        assert_eq!(from(&source, "a/one", 4).unwrap(), b"456789");
        assert_eq!(from(&source, "a/one", 9).unwrap(), b"9");
        // at its end and past it there is nothing of it, and it is there
        assert_eq!(from(&source, "a/one", 10).unwrap(), b"");
        assert_eq!(from(&source, "a/one", 1000).unwrap(), b"");
        assert_eq!(from(&source, ".empty", 0).unwrap(), b"");
        assert_eq!(from(&source, ".empty", 1).unwrap(), b"");
        assert_eq!(from(&source, "a/none", 0), None);
        assert_eq!(from(&source, "a/none", 4), None);
        assert!(from(&source, "a/big", 1 << 20).unwrap() == big[1 << 20..]);
    }

    // a part that is not the one that was asked for is not taken for it
    let rules = Rules {
        wrong_parts: true,
        ..Rules::default()
    };
    let source = HttpSource::new(&serve(store, rules), HttpAuth::None).unwrap();
    let mut out = Vec::new();
    let error = source.read_from(&k("a/one"), 4, &mut out).unwrap_err();
    assert_eq!(error.code(), "io");
    assert!(out.is_empty());
}

#[test]
fn the_metadata_of_an_object_is_what_the_server_says_as_a_bucket_does() {
    let store = store_with(&[("a/plain", b"plain")]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("index");
    std::fs::write(&file, b"{}").unwrap();
    let said = Meta::of("application/json")
        .with("docker-content-digest", "sha256:0a1b")
        .with("built-by", "a b");
    store.write(&k("a/index.json"), &file, &said).unwrap();

    // whichever bucket is behind the server, the names are the ones that
    // were written
    for begins in ["x-amz-meta-", "x-goog-meta-", "x-ms-meta-"] {
        let rules = Rules {
            metadata: Some(begins),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        assert_eq!(
            source.metadata(&k("a/index.json")).unwrap().unwrap(),
            said.metadata,
            "{begins}"
        );
        assert!(source.metadata(&k("a/plain")).unwrap().unwrap().is_empty());
        assert_eq!(source.metadata(&k("a/none")).unwrap(), None);
    }
    // a server that leaves the headers out says none of an object
    let source = HttpSource::new(&serve(store, Rules::default()), HttpAuth::None).unwrap();
    assert!(
        source
            .metadata(&k("a/index.json"))
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert_eq!(source.metadata(&k("a/none")).unwrap(), None);
}

#[test]
fn the_media_type_of_an_object_is_what_the_server_says() {
    let store = store_with(&[("a/plain", b"plain")]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("index");
    std::fs::write(&file, b"{}").unwrap();
    store
        .write(&k("a/index.json"), &file, &Meta::of("application/json"))
        .unwrap();
    let source = HttpSource::new(&serve(store, Rules::default()), HttpAuth::None).unwrap();
    assert_eq!(
        source.media_type(&k("a/index.json")).unwrap().as_deref(),
        Some("application/json")
    );
    assert_eq!(source.media_type(&k("a/plain")).unwrap(), None);
    assert_eq!(source.media_type(&k("a/none")).unwrap(), None);
}

/// A case: the key of an object, and the path it is asked for as, after the
/// store's root and a `/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    key: String,
    expect: Expect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Expect {
    result: String,
    path: String,
}

/// The cases, with the path of each written out by hand.
fn cases() -> Vec<Case> {
    let case = |name: &str, key: &str, path: &str| Case {
        name: name.to_string(),
        key: key.to_string(),
        expect: Expect {
            result: "ok".to_string(),
            path: path.to_string(),
        },
    };
    vec![
        case("plain", "blobs/sha256/0a1b2c", "blobs/sha256/0a1b2c"),
        case("the-slash-between-parts-stays", "a/b/c", "a/b/c"),
        case("unreserved", "a/B-c.d_e~0", "a/B-c.d_e~0"),
        case("a-colon", "blobs/sha256:0a1b2c", "blobs/sha256:0a1b2c"),
        case("an-at", "a/app@1.0.0", "a/app@1.0.0"),
        case("what-is-safe-in-a-part", "a/!$&'()*,;=", "a/!$&'()*,;="),
        case("a-name-that-begins-with-a-dot", ".marker", ".marker"),
        case("a-question-mark", "a/b?c", "a/b%3Fc"),
        case("a-hash", "a/b#c", "a/b%23c"),
        case("a-percent", "a/b%c", "a/b%25c"),
        case("what-looks-encoded", "a/b%20c", "a/b%2520c"),
        case("a-space", "a/b c", "a/b%20c"),
        case("a-plus", "a/b+c", "a/b%2Bc"),
        case("quotes-and-brackets", "a/\"<>[]", "a/%22%3C%3E%5B%5D"),
        case("braces-and-the-rest", "a/^`{|}", "a/%5E%60%7B%7C%7D"),
        case("a-tab", "a/b\tc", "a/b%09c"),
        case("not-ascii", "caf\u{e9}/\u{65e5}", "caf%C3%A9/%E6%97%A5"),
        // the key of an object that is named as a folder keeps its /
        case("a-folder", "v2/", "v2/"),
        case("a-folder-in-folders", "a/b c/d:e/", "a/b%20c/d:e/"),
        case(
            "every-one-in-a-key",
            "a b/c+d?e#f%g:h",
            "a%20b/c%2Bd%3Fe%23f%25g:h",
        ),
    ]
}

fn vectors() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/key_urls.json")
}

/// The file as it is written: a case to a line.
fn written(cases: &[Case]) -> String {
    let lines: Vec<String> = cases
        .iter()
        .map(|case| serde_json::to_string(case).unwrap())
        .collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

/// Each case's object is asked of a server, which says what path it was
/// asked for: that is the path of the case, and the object that is read is
/// the one under the key and no other.
fn run(cases: &[Case]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");

    let objects: Vec<(&str, &[u8])> = cases
        .iter()
        .map(|case| (case.key.as_str(), case.name.as_bytes()))
        .collect();
    // what a key that is not encoded would ask for instead
    let mut held = vec![("a/b", b"another object".as_slice())];
    held.extend(objects);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let rules = Rules {
        asked: Some(asked.clone()),
        ..Rules::default()
    };
    let source = HttpSource::new(&serve(store_with(&held), rules), HttpAuth::None).unwrap();
    for case in cases {
        assert_eq!(case.expect.result, "ok", "{}", case.name);
        asked.lock().unwrap().clear();
        assert_eq!(
            read(&source, &case.key).as_deref(),
            Some(case.name.as_bytes()),
            "{}",
            case.name
        );
        assert_eq!(
            *asked.lock().unwrap(),
            std::slice::from_ref(&case.expect.path),
            "{}",
            case.name
        );
        // and so is what there is of it, and a part of it
        assert_eq!(
            source.size(&k(&case.key)).unwrap(),
            Size::Known(case.name.len() as u64),
            "{}",
            case.name
        );
        assert_eq!(
            from(&source, &case.key, 1).as_deref(),
            Some(&case.name.as_bytes()[1..]),
            "{}",
            case.name
        );
        assert!(
            asked
                .lock()
                .unwrap()
                .iter()
                .all(|path| *path == case.expect.path),
            "{}",
            case.name
        );
    }
}

#[test]
fn a_key_is_asked_for_as_the_path_of_a_url() {
    run(&cases());
}

/// The committed vectors are the ones the cases generate.
#[test]
fn vectors_on_disk() {
    let path = vectors();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}; run regenerate_vectors", path.display()));
    let on_disk: Vec<Case> = serde_json::from_str(&text).unwrap();
    run(&on_disk);
    assert!(
        on_disk == cases() && text == written(&cases()),
        "{} is not what the cases generate: run regenerate_vectors",
        path.display()
    );
}

#[test]
#[ignore = "rewrites the vectors"]
fn regenerate_vectors() {
    std::fs::create_dir_all(vectors().parent().unwrap()).unwrap();
    std::fs::write(vectors(), written(&cases())).unwrap();
}

#[test]
fn a_url_is_https_and_holds_no_secret() {
    for url in [
        "https://hub.example/objects/a",
        "https://hub.example:8443/r/",
        "http://localhost:8080/r",
        "http://[::1]:8080/r",
    ] {
        HttpSource::new(url, HttpAuth::None).unwrap();
    }
    for url in [
        "http://hub.example/objects/a",
        "https://user:password@hub.example/r",
        "https://token@hub.example/r",
        "https://hub.example/r?region=x",
        "https://hub.example/r#stable",
        "https:///r",
        "s3://bucket/r",
        "hub.example/r",
        "https://hub.example/a b",
    ] {
        let error = HttpSource::new(url, HttpAuth::None).unwrap_err();
        assert_eq!(error.code(), "invalid-store", "{url}");
        let said = error.to_string();
        assert!(
            !said.contains("password") && !said.contains("token"),
            "{said}"
        );
    }
    // nothing is listening
    let source = HttpSource::new("http://127.0.0.1:9/r", HttpAuth::None).unwrap();
    let mut out = Vec::new();
    assert_eq!(source.read(&k("a"), &mut out).unwrap_err().code(), "io");
}

///     OSTORE_TLS=ok cargo test --features https --test https -- --ignored a_server_is_verified
///
/// With `SSL_CERT_FILE` naming a file with another authority alone, and
/// `OSTORE_TLS=refused`, the server is refused: the list that comes with the
/// program is not asked. With `SSL_CERT_FILE` naming an empty file, the
/// machine has no list and that one is used.
#[test]
#[ignore = "reaches the internet"]
fn a_server_is_verified_against_the_certificates_of_the_machine() {
    let source = HttpSource::new("https://static.crates.io", HttpAuth::None).unwrap();
    let got = source.size(&k("there-is-no-such-object"));
    match std::env::var("OSTORE_TLS").as_deref() {
        Ok("ok") => assert_eq!(got.unwrap(), Size::Missing),
        Ok("refused") => {
            let error = got.unwrap_err();
            assert_eq!(error.code(), "io");
            println!("{error}");
        }
        other => panic!("set OSTORE_TLS to ok or refused, not {other:?}"),
    }
}
