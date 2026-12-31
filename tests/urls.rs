//! Where a store is, as its URL says: worked out from the text alone, with
//! nothing opened.
//!
//! The cases are test vectors: `testdata/vectors/urls.json` is written from
//! them, and another implementation is held to the same file.
//!
//!     cargo test --test urls -- --ignored regenerate_vectors

use ostore::{Location, locate};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A case: a URL, and where the store it names is, or the code of the
/// error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    name: String,
    url: String,
    /// What is in the URL that the error does not say back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsaid: Option<String>,
    expect: Expect,
}

/// Where a store is: its kind and the parts a store of that kind has. Or
/// the code of the error, as `result`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Expect {
    result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bucket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn at(kind: &str) -> Expect {
    Expect {
        result: "ok".to_string(),
        kind: some(kind),
        ..Expect::default()
    }
}

/// The cases, with what is expected of each written out by hand.
fn cases() -> Vec<Case> {
    let case = |name: &str, url: &str, expect: Expect| Case {
        name: name.to_string(),
        url: url.to_string(),
        unsaid: None,
        expect,
    };
    let bad = |name: &str, url: &str| Case {
        name: name.to_string(),
        url: url.to_string(),
        unsaid: None,
        expect: Expect {
            result: "invalid-store".to_string(),
            ..Expect::default()
        },
    };
    let secret = |name: &str, url: &str, unsaid: &str| Case {
        unsaid: some(unsaid),
        ..bad(name, url)
    };
    let directory = |path: &str| Expect {
        path: some(path),
        ..at("directory")
    };
    let https = |root: &str| Expect {
        root: some(root),
        ..at("https")
    };
    let bucket = |kind: &str, bucket: &str, prefix: &str| Expect {
        bucket: some(bucket),
        prefix: some(prefix),
        ..at(kind)
    };
    let azure = |account: &str, container: &str, prefix: &str| Expect {
        account: some(account),
        container: some(container),
        prefix: some(prefix),
        ..at("azure")
    };
    vec![
        // what has no :// in it is the path of a directory, as it is written
        case("path", "/srv/objects", directory("/srv/objects")),
        case("path-relative", "objects/here", directory("objects/here")),
        case("path-a-dot", ".", directory(".")),
        case(
            "path-a-slash-at-its-end",
            "/srv/objects/",
            directory("/srv/objects/"),
        ),
        case(
            "path-a-space",
            "/srv/my objects",
            directory("/srv/my objects"),
        ),
        case(
            "path-what-a-url-has",
            "/srv/a?b#c@d",
            directory("/srv/a?b#c@d"),
        ),
        case(
            "path-a-scheme-and-no-slashes",
            "s3:bucket/a",
            directory("s3:bucket/a"),
        ),
        case("path-a-drive", "C:\\objects", directory("C:\\objects")),
        bad("path-empty", ""),
        // file://, with no host or localhost
        case("file", "file:///srv/objects", directory("/srv/objects")),
        case(
            "file-localhost",
            "file://localhost/srv/objects",
            directory("/srv/objects"),
        ),
        case(
            "file-a-slash-at-its-end",
            "file:///srv/objects/",
            directory("/srv/objects/"),
        ),
        case("file-the-root", "file:///", directory("/")),
        case(
            "file-nothing-is-decoded",
            "file:///srv/a%20b",
            directory("/srv/a%20b"),
        ),
        bad("file-no-path", "file://"),
        bad("file-localhost-and-no-path", "file://localhost"),
        bad("file-another-host", "file://other.example/srv/objects"),
        bad("file-relative", "file://relative/path"),
        bad("file-a-query", "file:///srv/objects?x=1"),
        bad("file-a-fragment", "file:///srv/objects#x"),
        bad("file-a-space", "file:///srv/a b"),
        bad("file-a-tab", "file:///srv/a\tb"),
        secret(
            "file-a-user",
            "file://user:SECRET@localhost/srv/objects",
            "SECRET",
        ),
        // https://, and http:// for this machine alone
        case(
            "https",
            "https://hub.example/objects/a",
            https("https://hub.example/objects/a"),
        ),
        case(
            "https-no-path",
            "https://hub.example",
            https("https://hub.example"),
        ),
        case(
            "https-a-slash-at-its-end",
            "https://hub.example/objects/",
            https("https://hub.example/objects"),
        ),
        case(
            "https-slashes-at-its-end",
            "https://hub.example/objects//",
            https("https://hub.example/objects"),
        ),
        case(
            "https-a-port",
            "https://hub.example:8443/r",
            https("https://hub.example:8443/r"),
        ),
        case(
            "https-an-address",
            "https://[2001:db8::1]:8443/r",
            https("https://[2001:db8::1]:8443/r"),
        ),
        case(
            "http-localhost",
            "http://localhost:8080/r",
            https("http://localhost:8080/r"),
        ),
        case(
            "http-localhost-no-port",
            "http://localhost/r",
            https("http://localhost/r"),
        ),
        case(
            "http-loopback",
            "http://127.0.0.1:8080/r",
            https("http://127.0.0.1:8080/r"),
        ),
        case(
            "http-loopback-v6",
            "http://[::1]:8080/r",
            https("http://[::1]:8080/r"),
        ),
        bad("http-another-host", "http://hub.example/objects"),
        bad(
            "http-a-host-that-begins-as-localhost",
            "http://localhost.example/r",
        ),
        bad("http-another-loopback", "http://127.0.0.2/r"),
        bad("https-no-host", "https:///r"),
        bad("https-a-query", "https://hub.example/r?region=x"),
        bad("https-a-fragment", "https://hub.example/r#stable"),
        bad("https-a-space", "https://hub.example/a b"),
        secret(
            "https-a-user-and-password",
            "https://user:SECRET@hub.example/r",
            "SECRET",
        ),
        secret("https-a-token", "https://SECRET@hub.example/r", "SECRET"),
        // s3://bucket/path
        case("s3", "s3://bucket/a/b", bucket("s3", "bucket", "a/b/")),
        case("s3-no-path", "s3://bucket", bucket("s3", "bucket", "")),
        case(
            "s3-a-slash-alone",
            "s3://bucket/",
            bucket("s3", "bucket", ""),
        ),
        case(
            "s3-a-slash-at-its-end",
            "s3://bucket/a/",
            bucket("s3", "bucket", "a/"),
        ),
        case(
            "s3-empty-parts",
            "s3://bucket//a///b//",
            bucket("s3", "bucket", "a/b/"),
        ),
        case(
            "s3-dots-in-the-bucket",
            "s3://hub.example/get",
            bucket("s3", "hub.example", "get/"),
        ),
        case(
            "s3-an-at-in-the-path",
            "s3://bucket/a@b",
            bucket("s3", "bucket", "a@b/"),
        ),
        bad("s3-no-bucket", "s3://"),
        bad("s3-no-bucket-and-a-path", "s3:///path"),
        bad("s3-a-query", "s3://bucket/path?region=us-west-2"),
        bad("s3-a-fragment", "s3://bucket/path#stable"),
        bad("s3-a-space", "s3://bucket/a b"),
        bad("s3-a-newline", "s3://bucket/a\nb"),
        secret("s3-a-user", "s3://KEY:SECRET@bucket/path", "SECRET"),
        // gs://bucket/path
        case("gs", "gs://bucket/a/b", bucket("gcs", "bucket", "a/b/")),
        case("gs-no-path", "gs://bucket", bucket("gcs", "bucket", "")),
        case(
            "gs-empty-parts",
            "gs://bucket//a/",
            bucket("gcs", "bucket", "a/"),
        ),
        bad("gs-no-bucket", "gs://"),
        bad("gs-a-query", "gs://bucket/path?project=mine"),
        bad("gs-a-fragment", "gs://bucket/path#stable"),
        bad("gs-a-space", "gs://bucket/a b"),
        bad("gs-another-scheme-for-it", "gcs://bucket/path"),
        secret("gs-a-user", "gs://KEY:SECRET@bucket/path", "SECRET"),
        // az://account/container/path
        case(
            "az",
            "az://account/container/a/b",
            azure("account", "container", "a/b/"),
        ),
        case(
            "az-no-path",
            "az://account/container",
            azure("account", "container", ""),
        ),
        case(
            "az-a-slash-at-its-end",
            "az://account/container/",
            azure("account", "container", ""),
        ),
        case(
            "az-empty-parts",
            "az://account//container//a//",
            azure("account", "container", "a/"),
        ),
        case(
            "az-the-shortest-names",
            "az://abc/abc",
            azure("abc", "abc", ""),
        ),
        case(
            "az-the-longest-account",
            "az://abcdefghijklmnopqrstuvwx/container",
            azure("abcdefghijklmnopqrstuvwx", "container", ""),
        ),
        case(
            "az-digits",
            "az://account1/2container-3",
            azure("account1", "2container-3", ""),
        ),
        case(
            "az-the-web-container",
            "az://account/$web/a",
            azure("account", "$web", "a/"),
        ),
        case(
            "az-the-root-container",
            "az://account/$root",
            azure("account", "$root", ""),
        ),
        bad("az-nothing", "az://"),
        bad("az-no-account", "az:///container/path"),
        bad("az-no-container", "az://account"),
        bad("az-no-container-and-a-slash", "az://account/"),
        bad("az-an-account-too-short", "az://ab/container"),
        bad(
            "az-an-account-too-long",
            "az://abcdefghijklmnopqrstuvwxy/container",
        ),
        bad("az-an-account-in-upper-case", "az://Account/container"),
        bad("az-an-account-with-a-dot", "az://evil.example/container"),
        bad("az-an-account-with-a-hyphen", "az://my-account/container"),
        bad("az-a-container-too-short", "az://account/ab"),
        bad("az-a-container-in-upper-case", "az://account/Container"),
        bad(
            "az-a-container-with-an-underscore",
            "az://account/con_tainer",
        ),
        bad(
            "az-a-container-that-begins-with-a-hyphen",
            "az://account/-container",
        ),
        bad(
            "az-a-container-that-ends-with-a-hyphen",
            "az://account/container-",
        ),
        bad(
            "az-a-container-with-two-hyphens",
            "az://account/con--tainer",
        ),
        bad("az-a-query", "az://account/container/path?sv=1"),
        bad("az-a-fragment", "az://account/container/path#stable"),
        bad("az-a-space", "az://account/container/a b"),
        bad("az-another-scheme-for-it", "azure://account/container/path"),
        bad(
            "az-as-a-lake-writes-it",
            "abfss://container@account.dfs.core.windows.net/path",
        ),
        secret(
            "az-a-user",
            "az://KEY:SECRET@account/container/path",
            "SECRET",
        ),
        // anything else
        bad("another-scheme", "ftp://host/path"),
        bad("a-scheme-in-upper-case", "S3://bucket/path"),
        bad("no-scheme", "://bucket/path"),
        secret(
            "another-scheme-and-a-user",
            "ftp://user:SECRET@host/path",
            "SECRET",
        ),
    ]
}

fn run(cases: &[Case]) {
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "two cases have one name");
    for case in cases {
        let got = match locate(&case.url) {
            Ok(Location::Directory { path }) => Expect {
                path: Some(path),
                ..at("directory")
            },
            Ok(Location::Https { root }) => Expect {
                root: Some(root),
                ..at("https")
            },
            Ok(Location::S3 { bucket, prefix }) => Expect {
                bucket: Some(bucket),
                prefix: Some(prefix),
                ..at("s3")
            },
            Ok(Location::Gcs { bucket, prefix }) => Expect {
                bucket: Some(bucket),
                prefix: Some(prefix),
                ..at("gcs")
            },
            Ok(Location::Azure {
                account,
                container,
                prefix,
            }) => Expect {
                account: Some(account),
                container: Some(container),
                prefix: Some(prefix),
                ..at("azure")
            },
            Ok(other) => panic!("{}: {other:?} is no kind of store here", case.name),
            Err(error) => {
                if let Some(unsaid) = &case.unsaid {
                    assert!(
                        !error.to_string().contains(unsaid),
                        "{}: {error}",
                        case.name
                    );
                }
                Expect {
                    result: error.code().to_string(),
                    ..Expect::default()
                }
            }
        };
        assert_eq!(got, case.expect, "{}", case.name);
        // What is opened is what is located: a URL that names no store is
        // refused by both, and none is opened to find that out.
        if case.expect.result != "ok" {
            for error in [
                ostore::open(&case.url).err(),
                ostore::open_source(&case.url).err(),
            ] {
                let error = error.unwrap_or_else(|| panic!("{} was opened", case.name));
                assert_eq!(error.code(), case.expect.result, "{}", case.name);
                if let Some(unsaid) = &case.unsaid {
                    assert!(
                        !error.to_string().contains(unsaid),
                        "{}: {error}",
                        case.name
                    );
                }
            }
        }
    }
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/urls.json")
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
fn urls() {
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
