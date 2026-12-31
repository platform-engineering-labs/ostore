# Changelog

Notable changes to ostore, newest first. Versions follow [semantic versioning](https://semver.org); while
the version is 0.x, a minor release may change the API.

## Unreleased

- **Stores:** `FsStore` in a directory and `MemoryStore` in memory, which are always there;
  `HttpSource` over HTTPS, `S3Store` in a bucket of S3, `GcsStore` in a bucket of Google Cloud
  Storage and `AzureStore` in a container of Azure Blob Storage, each behind a feature: `https`,
  `s3`, `gcs` and `azure`.
- **One interface:** `Source` for a store that is read and `Store` for one that is read and
  written. An object is read whole, from an offset, or only if it is not the version that is
  known; written plainly, or on the condition that there is none or that it is still the
  version that was read; copied in the store; deleted; and listed by how its key begins.
- **A media type** is said of an object when it is written, as a `Meta`. A bucket keeps it as
  the object's `Content-Type`, and `Source::media_type` says it back. A directory keeps none.
- **A `Cache-Control`** is said of an object when it is written, in its `Meta`, and a bucket
  keeps it as the object's. With none, none is set: no store takes one from an object's key. A
  library that wants `public, max-age=31536000, immutable` for what never changes and `no-cache`
  for what does says each itself.
- **Metadata** is said of an object when it is written, in its `Meta`, as names and their
  values: `Meta::none().with("docker-content-digest", "sha256:…")`. A bucket keeps it and
  answers each name as a header of its own, `x-amz-meta-<name>`, `x-goog-meta-<name>` or, with
  each `-` as `_`, `x-ms-meta-<name>`, which a rule in what serves the bucket can make another
  header of. A copy has it. `Source::metadata` says it back. A name is 1 to 64 lower case
  letters, digits and `-`, beginning with a letter, and a value 1 to 1024 bytes of printable
  ASCII with no space at its beginning or end: anything else is the new error
  `invalid-metadata`. A directory keeps none.
- **Over HTTPS, a key is written as the path of a URL:** `%`, `?`, `#`, a space, `+` and what
  else is not safe in a part of a path are percent-encoded, so that a key asks for the object
  under it and no other. `:` and `@` are sent as they are.
- **An object that is named as a folder** has a key that ends in `/`, which is made with
  `ObjectKey::folder` and not with `ObjectKey::new`: `v2/`, which answers a request for `/v2/`
  where a bucket is served. A bucket and memory hold it as any other object, and a listing has
  it. A directory cannot: there is none to read, and writing one is the new error
  `unsupported`. A listing of a bucket now has the objects whose keys end in `/`, which it
  passed over before.
- **`open` and `open_source`** make the store a URL names: `s3://`, `gs://`, `az://`,
  `https://` to read, `file://` or a path.
- **Errors** have codes: `invalid-store`, `invalid-key`, `access-denied`, `no-credentials`,
  `invalid-metadata`, `unsupported` and `io`.
