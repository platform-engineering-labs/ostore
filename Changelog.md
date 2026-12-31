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
- **Over HTTPS, a key is written as the path of a URL:** `%`, `?`, `#`, a space, `+` and what
  else is not safe in a part of a path are percent-encoded, so that a key asks for the object
  under it and no other. `:` and `@` are sent as they are.
- **`open` and `open_source`** make the store a URL names: `s3://`, `gs://`, `az://`,
  `https://` to read, `file://` or a path.
- **Errors** have codes: `invalid-store`, `invalid-key`, `access-denied`, `no-credentials` and
  `io`.
