# ostore

Objects in S3, Google Cloud Storage, Azure Blob Storage, over HTTPS and on a filesystem, behind
one interface. A Rust library.

A store holds objects under keys. Every store does the same things the same way:

- reads an object, whole or from an offset, and says its size and its media type;
- writes an object from a file, with a media type, a `Cache-Control` and metadata of the
  caller's own, and says the media type and the metadata back;
- says which version of an object it has, reads one only if it has changed, and writes one only
  if it is still the version that was read, or only if there is none. That is what lets two
  writers change a store without a lock that both must hold;
- copies an object to another key without the bytes passing through the caller;
- deletes objects, and lists them by how their keys begin.

The API is synchronous. The rules are in [Design.md](Design.md), and the cases every
implementation must agree on are in [testdata/vectors](testdata/vectors).

## Stores

A store is named by a URL:

| URL | Store | Feature |
|---|---|---|
| `s3://bucket/path` | a bucket of AWS S3 | `s3` |
| `gs://bucket/path` | a bucket of Google Cloud Storage | `gcs` |
| `az://account/container/path` | a container of Azure Blob Storage, after its storage account | `azure` |
| `https://host/path` | a server, which is read and not written; `http://` for `localhost` only | `https` |
| `file:///path`, or a path | a directory | always there |

There is a store in memory as well, `MemoryStore`, for tests.

No feature is on by default, and nothing is compiled for a store that is not asked for: the
clients for S3, Cloud Storage and Blob Storage are large.

```toml
[dependencies]
ostore = { git = "https://github.com/platform-engineering-labs/ostore", features = ["s3"] }
```

A bucket is used with the credentials the machine has, as each cloud's own tools find them. A
machine with none reads what anybody may read, and does not write. A machine whose credentials
are configured and cannot be got is an error, `access-denied`, and is not read as one with
none. Credentials can also be given: see `S3Credentials`, `GcsCredentials`, `AzureCredentials`
and `HttpAuth`.

Where a bucket is reached is fixed, and nothing configures it: S3 is AWS's commercial
partition (not China, not GovCloud, and not another store that speaks S3's protocol), and Blob
Storage is Azure's public cloud (`account.blob.core.windows.net`).

## Use

```rust
use ostore::{Got, Meta, ObjectKey, Prefix, Source, Store, When, Wrote};
use std::path::Path;

fn main() -> ostore::Result<()> {
    // `open_source` opens a store to read only, and takes https:// as well
    let store = ostore::open("s3://my-bucket/objects")?;

    // write a file under a key, with a media type
    let key = ObjectKey::new("greetings/hello.json")?;
    store.write(&key, Path::new("hello.json"), &Meta::of("application/json"))?;
    // and, for whatever serves the bucket, how long it may be kept:
    // Meta::of("application/json").cache_control("no-cache")

    // read it, with its version
    let mut contents = Vec::new();
    let Got::Found(Some(tag)) = store.read_versioned(&key, None, &mut contents)? else {
        panic!("the object is there, and S3 says its version");
    };

    // write it again only if nobody else has written it since
    let json = Meta::of("application/json");
    match store.write_if(&key, Path::new("hello.json"), &When::Is(tag), &json)? {
        Wrote::Written => {}
        Wrote::Conflict => println!("somebody else wrote it first: read it and try again"),
    }

    // copy it in the store, read the copy from byte 1, and list
    let copy = ObjectKey::new("greetings/copy.json")?;
    store.copy(&key, &copy)?;
    let mut rest = Vec::new();
    store.read_from(&copy, 1, &mut rest)?;
    for object in store.list(&Prefix::new("greetings/")?)? {
        println!("{} {}", object.key, object.size);
    }
    store.delete(&copy)?;
    Ok(())
}
```

Every error has a code, `Error::code()`, which does not change: `invalid-store`, `invalid-key`,
`access-denied`, `no-credentials`, `invalid-metadata`, `unsupported` and `io`.

`ostore::locate(url)` says where the store a URL names is, without opening it.

A key does not end in `/`, except one made with `ObjectKey::folder("v2/")`: an object named as a
folder, which a bucket holds like any other and a directory cannot (`unsupported`).

A store in a bucket drives its cloud's client on a runtime of its own. Do not call one from a
thread that is running asynchronous tasks: call it from a thread for blocking work, such as
tokio's `spawn_blocking`.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test                    # a directory and memory
cargo test --all-features     # and what does not reach a cloud
```

The test vectors, in `testdata/vectors`, are the cases another implementation must agree on.
The tests write them:

| File | What its cases are | Written by |
|---|---|---|
| `keys.json` | which text is a key, the key of an object named as a folder, or a prefix | `--test keys` |
| `tags.json` | which text is a version, as an entity tag and as a generation | `--test tags` |
| `urls.json` | where the store a URL names is: its kind and its parts, or the error | `--test urls` |
| `meta.json` | what is kept of a media type and a `Cache-Control`, where one is empty | `--test meta` |
| `metadata.json` | which names and values of metadata a store takes | `--test metadata` |
| `key_urls.json` | the path a key is asked for as over HTTPS | `--features https --test https` |
| `http_metadata.json` | the metadata that the headers a server answers are | `--features https --test https` |
| `redirects.json` | where a reader over HTTPS is sent on to, and where it says who it is | `--features https --lib` |
| `azure_metadata.json` | a name of metadata as Blob Storage has it, and back | `--features azure --lib` |

After changing a case, write them again:

```sh
for vectors in keys tags urls meta metadata; do
    cargo test --test "$vectors" -- --ignored regenerate_vectors
done
cargo test --features https --test https -- --ignored regenerate_vectors
cargo test --features https --lib -- --ignored regenerate_vectors
cargo test --features azure --lib -- --ignored regenerate_vectors
```

The tests that reach a cloud are ignored unless they are asked for. Each takes a place it may
write to, uses a path of its own under it, and deletes what it wrote:

```sh
OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --test s3 -- --ignored
OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored s3::
OSTORE_GCS_TEST=gs://bucket/path cargo test --features gcs --test gcs -- --ignored
OSTORE_AZURE_TEST=az://account/container/path cargo test --features azure --test azure -- --ignored
```

## License

[Apache-2.0](LICENSE)
