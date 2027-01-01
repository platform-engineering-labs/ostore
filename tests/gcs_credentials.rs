//! What a store in Cloud Storage takes a machine's credentials to be, where
//! the machine's metadata service is asked for them: a server of this
//! test's own stands in for the service.
//!
//! This is one test, and is in a file of its own, because it says where
//! the metadata service is in the environment, which is every test's.

#![cfg(feature = "gcs")]

use ostore::{GcsCredentials, GcsStore, Meta, ObjectKey, Store};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

/// A metadata service that answers everything with `status`. Returns its
/// host and port.
fn serve(status: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut stream = stream;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header.trim().is_empty() {
                            break;
                        }
                    }
                    let head = format!(
                        "HTTP/1.1 {status}\r\nMetadata-Flavor: Google\r\nContent-Length: 2\r\n\r\n{{}}"
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                }
            });
        }
    });
    format!("127.0.0.1:{port}")
}

#[test]
fn credentials_that_cannot_be_got_are_an_error_and_none_are_none() {
    // a machine with no file that says who asks
    let home = tempfile::tempdir().unwrap();
    // SAFETY: this is the one test of this program, and nothing else of it
    // reads the environment while it is changed.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    }
    let at = |host: &str| {
        // SAFETY: as above.
        unsafe { std::env::set_var("GCE_METADATA_HOST", host) };
        GcsStore::new("gs://bucket/path", GcsCredentials::Ambient)
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"contents").unwrap();
    let key = ObjectKey::new("a/one").unwrap();

    // A metadata service that answers, and cannot give credentials now:
    // the machine has them, and they could not be got.
    for status in [
        "500 Internal Server Error",
        "503 Service Unavailable",
        "429 Too Many Requests",
    ] {
        let error = at(&serve(status))
            .err()
            .unwrap_or_else(|| panic!("{status}: the store is read as anybody may read it"));
        assert_eq!(error.code(), "access-denied", "{status}: {error}");
        assert!(error.to_string().contains("gs://bucket/path"), "{error}");
    }
    // one that is named and does not answer at all
    let error = at("127.0.0.1:9").expect_err("nothing answers there");
    assert_eq!(error.code(), "access-denied", "{error}");

    // A metadata service that says the machine has no account: it has
    // none, and the store is read as anybody may read it and not written.
    for status in ["404 Not Found", "403 Forbidden"] {
        let store = at(&serve(status)).unwrap_or_else(|error| panic!("{status}: {error}"));
        let error = store.write(&key, &file, &Meta::none()).unwrap_err();
        assert_eq!(error.code(), "no-credentials", "{status}");
    }

    // And a machine that names no metadata service, and is not at Google,
    // has none: it is not made to wait long, and it is no error.
    // SAFETY: as above.
    unsafe { std::env::remove_var("GCE_METADATA_HOST") };
    let asked = std::time::Instant::now();
    match GcsStore::new("gs://bucket/path", GcsCredentials::Ambient) {
        // on a machine at Google, it has its own
        Ok(store) => {
            let wrote = store.write(&key, &file, &Meta::none());
            if let Err(error) = wrote {
                assert_ne!(error.code(), "access-denied", "{error}");
            }
        }
        Err(error) => panic!("a machine with no credentials is no error: {error}"),
    }
    assert!(asked.elapsed() < std::time::Duration::from_secs(10));
}
