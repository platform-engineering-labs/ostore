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
    /// Headers that are sent with every object, as they are.
    headers: Vec<(String, Vec<u8>)>,
    /// What is sent as an object's `ETag`, as it is, and not its version.
    tag: Option<&'static str>,
    /// Where every request is sent on to, and with which status: the root
    /// of another server.
    sends_on: Option<(u16, String)>,
    /// Where what each request said is put: who asks, and which version is
    /// known.
    heard: Option<Arc<Mutex<Vec<Heard>>>>,
    /// Answer every request for an object as if it had not changed, whether
    /// or not the request said which version is known.
    unchanged_always: bool,
    /// Send half of an object and no more, and close.
    cut_short: bool,
}

/// What a request said.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Heard {
    path: String,
    authorization: Option<String>,
    if_none_match: Option<String>,
    range: Option<String>,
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
        let mut heard = Heard {
            path: path.clone(),
            authorization: None,
            if_none_match: None,
            range: None,
        };
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            match name.to_ascii_lowercase().as_str() {
                "authorization" => {
                    auth = Some(value.trim().to_string());
                    heard.authorization = auth.clone();
                }
                "if-none-match" => {
                    known = Some(Tag(value.trim().trim_matches('"').to_string()));
                    heard.if_none_match = Some(value.trim().to_string());
                }
                // `bytes=5-`, which is all that is asked for here
                "range" => {
                    heard.range = Some(value.trim().to_string());
                    let asked = value.trim().strip_prefix("bytes=").unwrap();
                    from = Some(asked.strip_suffix('-').unwrap().parse::<usize>().unwrap());
                }
                _ => {}
            }
        }
        if let Some(all) = &rules.heard {
            all.lock().unwrap().push(heard);
        }
        let mut reply = |status: &str, tag: Option<&str>, more: &str, body: &[u8]| {
            let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
            match (rules.tag, tag.filter(|_| !rules.no_tags)) {
                (Some(raw), Some(_)) => head.push_str(&format!("ETag: {raw}\r\n")),
                (None, Some(tag)) => head.push_str(&format!("ETag: \"{tag}\"\r\n")),
                _ => {}
            }
            head.push_str(more);
            let mut head = head.into_bytes();
            if status.starts_with('2') {
                for (name, value) in &rules.headers {
                    head.extend_from_slice(name.as_bytes());
                    head.extend_from_slice(b": ");
                    head.extend_from_slice(value);
                    head.extend_from_slice(b"\r\n");
                }
            }
            head.extend_from_slice(b"\r\n");
            stream.write_all(&head).unwrap();
            if method != "HEAD" && rules.cut_short && status.starts_with('2') {
                stream.write_all(&body[..body.len() / 2]).unwrap();
                stream.flush().unwrap();
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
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
        // sent on to another server, at the same path under its root
        if let Some((status, root)) = &rules.sends_on {
            let more = format!("Location: {root}/{key}\r\n");
            reply(&format!("{status} Sent On"), None, &more, b"");
            continue;
        }
        // Sent on by this server to itself, so many times: `hop/3/a/one` is
        // sent on three times before it is `a/one`. `nowhere/` is sent on
        // and not told where.
        if let Some((hops, rest)) = key.strip_prefix("hop/").and_then(|at| at.split_once('/')) {
            let more = match hops.parse::<usize>().unwrap() {
                0 => format!("Location: /objects/a/{rest}\r\n"),
                hops => format!("Location: /objects/a/hop/{}/{rest}\r\n", hops - 1),
            };
            reply("307 Sent On", None, &more, b"");
            continue;
        }
        if key.starts_with("nowhere/") {
            reply("302 Sent On", None, "", b"");
            continue;
        }
        // Sent on to the server that is named, at this machine or another
        // name for it: `via/localhost:8080/a/one` is `a/one` there.
        if let Some((there, rest)) = key.strip_prefix("via/").and_then(|at| at.split_once('/')) {
            let more = format!("Location: http://{there}/objects/a/{rest}\r\n");
            reply("302 Sent On", None, &more, b"");
            continue;
        }
        if rules.unchanged_always {
            reply("304 Not Modified", None, "", b"");
            continue;
        }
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
    std::fs::write(answered_path(), answered_written(&answered())).unwrap();
}

/// A case: the headers a server answers of an object, and the metadata of
/// the object that they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Answered {
    name: String,
    /// Each header as its name and its value, in the order they are sent.
    headers: Vec<(String, String)>,
    expect: Kept,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    result: String,
    metadata: std::collections::BTreeMap<String, String>,
}

/// The cases, with the metadata of each written out by hand.
fn answered() -> Vec<Answered> {
    let case = |name: &str, headers: &[(&str, &str)], metadata: &[(&str, &str)]| Answered {
        name: name.to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        expect: Kept {
            result: "ok".to_string(),
            metadata: metadata
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        },
    };
    vec![
        case("none", &[], &[]),
        case(
            "s3",
            &[("x-amz-meta-docker-content-digest", "sha256:0a1b")],
            &[("docker-content-digest", "sha256:0a1b")],
        ),
        case(
            "cloud-storage",
            &[("x-goog-meta-docker-content-digest", "sha256:0a1b")],
            &[("docker-content-digest", "sha256:0a1b")],
        ),
        case(
            "blob-storage-has-an-underscore-for-a-hyphen",
            &[("x-ms-meta-docker_content_digest", "sha256:0a1b")],
            &[("docker-content-digest", "sha256:0a1b")],
        ),
        case(
            "an-underscore-from-s3-stays",
            &[("x-amz-meta-a_b", "1"), ("x-goog-meta-c_d", "2")],
            &[("a_b", "1"), ("c_d", "2")],
        ),
        case(
            "names-of-each",
            &[
                ("x-ms-meta-c", "3"),
                ("x-goog-meta-b", "2"),
                ("x-amz-meta-a", "1"),
            ],
            &[("a", "1"), ("b", "2"), ("c", "3")],
        ),
        case(
            "a-header-in-upper-case",
            &[("X-Amz-Meta-Digest", "SHA256:0A1B")],
            &[("digest", "SHA256:0A1B")],
        ),
        case(
            "s3-before-cloud-storage",
            &[("x-goog-meta-a", "goog"), ("x-amz-meta-a", "amz")],
            &[("a", "amz")],
        ),
        case(
            "cloud-storage-before-blob-storage",
            &[("x-ms-meta-a", "ms"), ("x-goog-meta-a", "goog")],
            &[("a", "goog")],
        ),
        case(
            "s3-before-blob-storage-under-its-other-name",
            &[("x-ms-meta-a_b", "ms"), ("x-amz-meta-a-b", "amz")],
            &[("a-b", "amz")],
        ),
        case(
            "two-of-blob-storage-that-are-one-name",
            &[("x-ms-meta-a_b", "underscore"), ("x-ms-meta-a-b", "hyphen")],
            &[("a-b", "hyphen")],
        ),
        case(
            "two-of-blob-storage-that-are-one-name-the-other-way",
            &[("x-ms-meta-a-b", "hyphen"), ("x-ms-meta-a_b", "underscore")],
            &[("a-b", "hyphen")],
        ),
        case(
            "a-header-sent-twice",
            &[("x-amz-meta-a", "first"), ("x-amz-meta-a", "second")],
            &[("a", "first")],
        ),
        case(
            "spaces-around-a-value",
            &[("x-amz-meta-a", "  a b \t")],
            &[("a", "a b")],
        ),
        case(
            "a-value-that-is-empty",
            &[("x-amz-meta-a", "")],
            &[("a", "")],
        ),
        case(
            "a-value-that-is-not-ascii",
            &[("x-amz-meta-a", "caf\u{e9}"), ("x-amz-meta-b", "kept")],
            &[("b", "kept")],
        ),
        case(
            "after-a-value-that-is-not-ascii-the-next-is-taken",
            &[("x-amz-meta-a", "caf\u{e9}"), ("x-goog-meta-a", "goog")],
            &[("a", "goog")],
        ),
        case("no-name", &[("x-amz-meta-", "1"), ("x-ms-meta-", "2")], &[]),
        case(
            "other-headers",
            &[
                ("x-amz-request-id", "1"),
                ("x-amz-metadata", "2"),
                ("x-meta-a", "3"),
                ("amz-meta-a", "4"),
                ("x-oss-meta-a", "5"),
                ("content-language", "en"),
            ],
            &[],
        ),
    ]
}

fn answered_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/http_metadata.json")
}

fn answered_written(cases: &[Answered]) -> String {
    let lines: Vec<String> = cases
        .iter()
        .map(|case| serde_json::to_string(case).unwrap())
        .collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

/// Each case's headers are sent by a server, and the metadata that is read
/// of the object is the case's.
fn run_answered(cases: &[Answered]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");
    let store = store_with(&[("a/one", b"one")]);
    for case in cases {
        assert_eq!(case.expect.result, "ok", "{}", case.name);
        let rules = Rules {
            headers: case
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone().into_bytes()))
                .collect(),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        assert_eq!(
            source.metadata(&k("a/one")).unwrap().unwrap(),
            case.expect.metadata,
            "{}",
            case.name
        );
        assert_eq!(source.metadata(&k("a/none")).unwrap(), None);
    }
}

#[test]
fn metadata_is_what_the_headers_of_a_bucket_say() {
    run_answered(&answered());
}

/// The committed vectors are the ones the cases generate.
#[test]
fn metadata_vectors_on_disk() {
    let path = answered_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}; run regenerate_vectors", path.display()));
    let on_disk: Vec<Answered> = serde_json::from_str(&text).unwrap();
    run_answered(&on_disk);
    assert!(
        on_disk == answered() && text == answered_written(&answered()),
        "{} is not what the cases generate: run regenerate_vectors",
        path.display()
    );
}

/// A value that is not text at all, which a vector cannot hold, is passed
/// over as one that is not ASCII is.
#[test]
fn a_header_that_is_not_text_is_passed_over() {
    let store = store_with(&[("a/one", b"one")]);
    let rules = Rules {
        headers: vec![
            ("x-amz-meta-a".to_string(), vec![0xff, 0xfe]),
            ("x-amz-meta-b".to_string(), b"kept".to_vec()),
            ("x-goog-meta-c".to_string(), vec![b'a', 0x80]),
        ],
        ..Rules::default()
    };
    let source = HttpSource::new(&serve(store, rules), HttpAuth::None).unwrap();
    let kept = source.metadata(&k("a/one")).unwrap().unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept["b"], "kept");
}

/// A server that has no `ETag` written as one is tells no version of an
/// object from the next, and a tag that a server could not have given is
/// not said to one.
#[test]
fn a_version_is_an_entity_tag_or_none() {
    let store = store_with(&[("a/one", b"one")]);
    let read = |tag: Option<&'static str>, known: Option<&str>| {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let rules = Rules {
            tag,
            heard: Some(heard.clone()),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        let known = known.map(|tag| Tag(tag.to_string()));
        let mut out = Vec::new();
        let got = source
            .read_versioned(&k("a/one"), known.as_ref(), &mut out)
            .unwrap();
        let said = heard.lock().unwrap()[0].if_none_match.clone();
        (got, out, said)
    };
    let found = |tag: &str| Got::Found(Some(Tag(tag.to_string())));
    // what a server gives as an entity tag is the version, as it is given
    assert_eq!(read(Some("\"abc\""), None).0, found("\"abc\""));
    assert_eq!(read(Some("W/\"abc\""), None).0, found("W/\"abc\""));
    assert_eq!(read(Some("  \"abc\"  "), None).0, found("\"abc\""));
    // and what is not written as one is no version
    for tag in ["abc", "*", "\"abc", "\"a b\"", "\"a\", \"b\""] {
        assert_eq!(read(Some(tag), None).0, Got::Found(None), "{tag}");
    }
    // a tag that is one is said to the server, and no other is: the object
    // is read
    assert_eq!(read(None, Some("\"abc\"")).2.as_deref(), Some("\"abc\""));
    for known in ["*", "", "abc", "W/*", "\"a b\""] {
        let (got, out, said) = read(None, Some(known));
        assert_eq!(said, None, "{known:?}");
        assert!(matches!(got, Got::Found(Some(_))), "{known:?}: {got:?}");
        assert_eq!(out, b"one", "{known:?}");
    }
}

/// Where a server sends a reader on, the reader goes: for the object, for
/// a part of it, for what there is of it, and with the version it knows.
#[test]
fn a_reader_follows_where_a_server_sends_it() {
    let store = store_with(&[("a/one", b"0123456789")]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("typed");
    std::fs::write(&file, b"{}").unwrap();
    store
        .write(&k("a/typed"), &file, &Meta::of("application/json"))
        .unwrap();
    for status in [301, 302, 303, 307, 308] {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let there = serve(
            store.clone(),
            Rules {
                heard: Some(heard.clone()),
                ..Rules::default()
            },
        );
        let rules = Rules {
            sends_on: Some((status, there)),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        assert_eq!(read(&source, "a/one").unwrap(), b"0123456789", "{status}");
        assert_eq!(read(&source, "a/none"), None, "{status}");
        assert_eq!(from(&source, "a/one", 4).unwrap(), b"456789", "{status}");
        assert_eq!(source.size(&k("a/one")).unwrap(), Size::Known(10));
        assert_eq!(
            source.media_type(&k("a/typed")).unwrap().as_deref(),
            Some("application/json"),
            "{status}"
        );
        let mut out = Vec::new();
        let Got::Found(Some(tag)) = source.read_versioned(&k("a/one"), None, &mut out).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            source
                .read_versioned(&k("a/one"), Some(&tag), &mut out)
                .unwrap(),
            Got::Unchanged,
            "{status}"
        );
        // the part that was asked for, and the version that is known, are
        // said to the server the reader was sent on to
        let heard = heard.lock().unwrap();
        assert!(
            heard
                .iter()
                .any(|said| said.range.as_deref() == Some("bytes=4-"))
        );
        assert!(
            heard
                .iter()
                .any(|said| said.if_none_match.as_ref() == Some(&tag.0))
        );
    }
}

/// A reader is sent on ten times at most, and one that is sent on and not
/// told where has nowhere to go.
#[test]
fn a_reader_is_sent_on_ten_times_and_no_more() {
    let store = store_with(&[("a/one", b"one")]);
    let source = HttpSource::new(&serve(store, Rules::default()), HttpAuth::None).unwrap();
    assert_eq!(read(&source, "hop/0/a/one").unwrap(), b"one");
    assert_eq!(read(&source, "hop/9/a/one").unwrap(), b"one");
    assert_eq!(source.size(&k("hop/9/a/one")).unwrap(), Size::Known(3));
    let mut out = Vec::new();
    for key in ["hop/10/a/one", "hop/30/a/one", "nowhere/a/one"] {
        let error = source.read(&k(key), &mut out).unwrap_err();
        assert_eq!(error.code(), "io", "{key}: {error}");
        let error = source.size(&k(key)).unwrap_err();
        assert_eq!(error.code(), "io", "{key}: {error}");
    }
    assert!(out.is_empty());
}

/// Who a reader is is said to the server that was asked, and to no server
/// it is sent on to: not one at another host, not one at another port, and
/// not the same server again.
#[test]
fn who_a_reader_is_is_not_said_where_it_is_sent_on() {
    let store = store_with(&[("a/one", b"one")]);
    let auth = || HttpAuth::Bearer("t0ken".to_string());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let there = serve(
        store.clone(),
        Rules {
            heard: Some(heard.clone()),
            ..Rules::default()
        },
    );
    // the same server by another name is another host, and the server as
    // it is named is another port of the same host
    let other_host = there.replace("127.0.0.1", "localhost");
    for (status, there) in [(302, there.clone()), (307, there), (302, other_host)] {
        heard.lock().unwrap().clear();
        let first = Arc::new(Mutex::new(Vec::new()));
        let rules = Rules {
            auth: Some("Bearer t0ken".to_string()),
            sends_on: Some((status, there.clone())),
            heard: Some(first.clone()),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), auth()).unwrap();
        assert_eq!(read(&source, "a/one").unwrap(), b"one", "{there}");
        assert_eq!(source.size(&k("a/one")).unwrap(), Size::Known(3));
        let first = first.lock().unwrap();
        assert!(!first.is_empty());
        assert!(
            first
                .iter()
                .all(|said| said.authorization.as_deref() == Some("Bearer t0ken"))
        );
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 2, "{there}");
        assert!(
            heard.iter().all(|said| said.authorization.is_none()),
            "{there}: {heard:?}"
        );
    }

    // a reader that is sent away says no more who it is, and one that
    // wants to know refuses it
    let rules = Rules {
        auth: Some("Bearer t0ken".to_string()),
        ..Rules::default()
    };
    let wants = serve(store.clone(), rules);
    let source = HttpSource::new(&wants, auth()).unwrap();
    let other_port = serve(
        store.clone(),
        Rules {
            sends_on: Some((302, wants.clone())),
            ..Rules::default()
        },
    );
    let away = other_port
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/objects/a"))
        .unwrap();
    let mut out = Vec::new();
    let error = source
        .read(&k(&format!("via/{away}/a/one")), &mut out)
        .unwrap_err();
    assert_eq!(error.code(), "access-denied", "{error}");
}

/// Who a reader is is said again where it is sent on to the same place:
/// the same scheme, host and port as the store's own. So a server that
/// wants to know who reads, and sends a reader on to another path of its
/// own, is read.
#[test]
fn who_a_reader_is_is_said_again_at_the_same_place() {
    let store = store_with(&[("a/one", b"one")]);
    let auth = || HttpAuth::Bearer("t0ken".to_string());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let rules = Rules {
        auth: Some("Bearer t0ken".to_string()),
        heard: Some(heard.clone()),
        ..Rules::default()
    };
    let root = serve(store.clone(), rules);
    let source = HttpSource::new(&root, auth()).unwrap();
    // sent on by a path alone, once and many times
    for key in ["hop/0/a/one", "hop/9/a/one"] {
        heard.lock().unwrap().clear();
        assert_eq!(read(&source, key).unwrap(), b"one", "{key}");
        assert_eq!(source.size(&k(key)).unwrap(), Size::Known(3), "{key}");
        let heard = heard.lock().unwrap();
        assert!(heard.len() >= 4, "{key}");
        assert!(
            heard
                .iter()
                .all(|said| said.authorization.as_deref() == Some("Bearer t0ken")),
            "{key}: {heard:?}"
        );
    }
    // sent on by a whole URL that is the same place
    let here = root
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/objects/a"))
        .unwrap();
    assert_eq!(read(&source, &format!("via/{here}/a/one")).unwrap(), b"one");

    // A host is the same whatever case it is written in.
    let port = here.rsplit_once(':').unwrap().1;
    let named = HttpSource::new(&format!("http://localhost:{port}/objects/a"), auth()).unwrap();
    heard.lock().unwrap().clear();
    let key = format!("via/LocalHost:{port}/a/one");
    assert_eq!(read(&named, &key).unwrap(), b"one");
    assert!(
        heard
            .lock()
            .unwrap()
            .iter()
            .all(|said| said.authorization.is_some())
    );
    // and another name for the same server is another host
    heard.lock().unwrap().clear();
    let mut out = Vec::new();
    let error = named
        .read(&k(&format!("via/127.0.0.1:{port}/a/one")), &mut out)
        .unwrap_err();
    assert_eq!(error.code(), "access-denied", "{error}");
    let said = heard.lock().unwrap().clone();
    assert_eq!(said.len(), 2);
    assert!(said[0].authorization.is_some() && said[1].authorization.is_none());

    // A reader that was sent away and comes back does not say who it is
    // again: once it is not said, it is not said for that request.
    let away = serve(store, Rules::default());
    let away = away
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/objects/a"))
        .unwrap();
    heard.lock().unwrap().clear();
    let key = format!("via/{away}/via/{here}/a/one");
    let error = source.read(&k(&key), &mut out).unwrap_err();
    assert_eq!(error.code(), "access-denied", "{error}");
    let said = heard.lock().unwrap().clone();
    assert_eq!(said.len(), 2, "{said:?}");
    assert_eq!(said[0].authorization.as_deref(), Some("Bearer t0ken"));
    assert_eq!(said[1].authorization, None);
    assert_eq!(said[1].path, "/objects/a/a/one");
    // and the next request says it again
    assert_eq!(read(&source, "a/one").unwrap(), b"one");
}

/// A reader goes where it is sent on with 301, 302, 303, 307 and 308, and
/// with no other answer: any other that begins with a 3 is an error,
/// whether or not it says where.
#[test]
fn a_reader_is_sent_on_by_five_answers_and_no_other() {
    let store = store_with(&[("a/one", b"one")]);
    let there = serve(store.clone(), Rules::default());
    for status in [300, 305, 306, 310, 399] {
        let rules = Rules {
            sends_on: Some((status, there.clone())),
            ..Rules::default()
        };
        let source = HttpSource::new(&serve(store.clone(), rules), HttpAuth::None).unwrap();
        let mut out = Vec::new();
        let error = source.read(&k("a/one"), &mut out).unwrap_err();
        assert_eq!(error.code(), "io", "{status}: {error}");
        assert!(out.is_empty(), "{status}");
        assert_eq!(source.size(&k("a/one")).unwrap_err().code(), "io");
        let error = source
            .read_versioned(&k("a/one"), None, &mut out)
            .unwrap_err();
        assert_eq!(error.code(), "io", "{status}");
    }
}

/// An answer that an object has not changed, to a reader that did not say
/// which version it knows, is an error: there is nothing it has not changed
/// from.
#[test]
fn unchanged_is_an_answer_to_a_version_that_was_said() {
    let store = store_with(&[("a/one", b"one")]);
    let rules = Rules {
        unchanged_always: true,
        ..Rules::default()
    };
    let source = HttpSource::new(&serve(store, rules), HttpAuth::None).unwrap();
    let mut out = Vec::new();
    assert_eq!(source.read(&k("a/one"), &mut out).unwrap_err().code(), "io");
    assert_eq!(
        source
            .read_from(&k("a/one"), 1, &mut out)
            .unwrap_err()
            .code(),
        "io"
    );
    assert_eq!(source.size(&k("a/one")).unwrap_err().code(), "io");
    assert_eq!(source.media_type(&k("a/one")).unwrap_err().code(), "io");
    assert_eq!(source.metadata(&k("a/one")).unwrap_err().code(), "io");
    assert_eq!(
        source
            .read_versioned(&k("a/one"), None, &mut out)
            .unwrap_err()
            .code(),
        "io"
    );
    // a version that is no entity tag was not said to the server either
    for known in ["*", "", "abc"] {
        let known = Tag(known.to_string());
        let error = source
            .read_versioned(&k("a/one"), Some(&known), &mut out)
            .unwrap_err();
        assert_eq!(error.code(), "io", "{known:?}");
    }
    // and to one that was, it is that the object has not changed
    let known = Tag("\"abc\"".to_string());
    assert_eq!(
        source
            .read_versioned(&k("a/one"), Some(&known), &mut out)
            .unwrap(),
        Got::Unchanged
    );
    assert!(out.is_empty());
}

/// A writer that takes so many bytes and no more.
struct Full(usize);

impl Write for Full {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self.0.checked_sub(bytes.len()) {
            Some(left) => {
                self.0 = left;
                Ok(bytes.len())
            }
            None => Err(std::io::Error::other("the disk is full")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A read that fails part of the way says what it was reading, and how
/// much of it had been written: whether it is the server that stopped, or
/// whoever reads that took no more.
#[test]
fn a_read_that_fails_part_of_the_way_says_where_it_was() {
    let big = vec![7u8; 100_000];
    let store = store_with(&[("a/big", &big)]);
    let rules = Rules {
        cut_short: true,
        ..Rules::default()
    };
    let root = serve(store.clone(), rules);
    let source = HttpSource::new(&root, HttpAuth::None).unwrap();
    let at = format!("{root}/a/big");
    let mut out = Vec::new();
    let error = source.read(&k("a/big"), &mut out).unwrap_err();
    assert_eq!(error.code(), "io");
    let said = error.to_string();
    assert!(said.contains(&at), "{said}");
    assert_eq!(out.len(), 50_000);
    assert!(said.contains("50000 bytes"), "{said}");
    // so does a read of an object with its version, and of a part of it
    let mut out = Vec::new();
    let error = source
        .read_versioned(&k("a/big"), None, &mut out)
        .unwrap_err();
    assert!(error.to_string().contains(&at), "{error}");
    let mut out = Vec::new();
    let error = source.read_from(&k("a/big"), 10, &mut out).unwrap_err();
    assert!(error.to_string().contains(&at), "{error}");

    // whoever reads takes no more
    let source = HttpSource::new(&serve(store, Rules::default()), HttpAuth::None).unwrap();
    let error = source.read(&k("a/big"), &mut Full(30_000)).unwrap_err();
    assert_eq!(error.code(), "io");
    let said = error.to_string();
    assert!(said.contains("/objects/a/a/big"), "{said}");
    assert!(said.contains("the disk is full"), "{said}");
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
