# Changelog

Notable changes to ostore, newest first. Versions follow [semantic versioning](https://semver.org); while
the version is 0.x, a minor release may change the API.

## v0.1.0 - 2026-12-31

The first release.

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
- **A version that a store could not have given is one the object is not:** writing on the
  condition that the object is it is a conflict, with nothing asked of the store, and reading
  with it reads the object. A version of S3, Blob Storage and a server is an entity tag,
  `"…"` or `W/"…"`, and one of Cloud Storage a number above zero: `*`, no text and `0`, which
  those stores read as something else, are none. `Tag::is_entity_tag` and `Tag::generation`
  say whether a tag is written as one. A server whose `ETag` is not an entity tag has no
  version.
- **Over HTTPS, a reader is sent on by `301`, `302`, `303`, `307` and `308`,** ten times at
  most, and by no other answer. Who the reader is is said again where the scheme, the host and
  the port are the store's own, and nowhere else. An answer of `304` to a reader that said no
  version is an error.
- **What is a directory is no object:** with `a/b` written in a directory, there is none under
  `a`, and deleting it removes nothing. Writing one there is `io`.
- **A directory keeps names for itself:** a name that begins `.ostore-`, and `.lock`. Writers
  lock `.lock`, as they always have, so that writers of any version may write to one directory
  at once, and an object is written to `.ostore-tmp-…` before it takes its name.
  No object is under such a name in a directory, none is listed, and writing one is
  `unsupported`. Under what is a file there is nothing, as in a bucket, and no error.
- **An empty media type or `Cache-Control` is none.**
- **`locate`** says where the store a URL names is, as a `Location`, from the text of the URL
  alone.
- **`open` and `open_source`** make the store a URL names: `s3://`, `gs://`, `az://`,
  `https://` to read, `file://` or a path.
- **Errors** have codes: `invalid-store`, `invalid-key`, `access-denied`, `no-credentials`,
  `invalid-metadata`, `unsupported` and `io`.
