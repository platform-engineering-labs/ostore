# Design

The rules ostore follows, written so that another implementation can follow them too. The test
vectors in `testdata/vectors` hold the cases that every implementation must agree on.

## Stores

A store holds objects under keys: a directory, a bucket, or a server that is read. Besides
reading, writing, copying, deleting and listing objects, a store does two things that what is
built on it depends on:

- **It says which version of an object it has,** so that an object that has not changed is not
  fetched again. In a directory the version is the digest of the file's bytes, worked out when
  it is asked for and stored nowhere.
- **It writes an object on a condition:** only if there is none, or only if it is still the
  version that was read. In a directory this is done while a lock on the object's directory is
  held, in a file named `.lock`, which is not an object. Reading takes no lock: an object is
  put in place whole.

That is what lets two writers change a store without a lock that both must hold: each reads an
object and its version, and writes it back on the condition that it is still that version. The
one whose condition does not hold reads it again and does its work over.

Only an object that changes needs a version. One that is written once, under a name that has its
version or its digest in it, is read and written plainly.

### Keys

- **A key is checked once, when it is made,** and every store is handed keys that are sound:
  parts with `/` between them, none of them empty, `.` or `..`, and with no `\` and no NUL. No
  store checks a key again, and a directory, memory, a web server and a bucket take the same
  keys. What is not a key is `invalid-key`.
- **A key is text, in UTF-8.** Nothing else of it is held to anything: it has whatever
  characters it has, as they are written, and two keys are one where their bytes are the same.
  Bytes that are not UTF-8 are no key, and where a language lets text hold such bytes, a key
  that has them is `invalid-key`. No vector has such a key: a vector is text itself, and cannot
  hold one.
- **An object that is named as a folder** has a key that ends in `/`: a key, as above, and one
  `/` after it. `v2/` is one, and `a/b/`; `/` is not, and `a//` is not. It is what answers a
  request for a path that ends in `/`, where a bucket is served over HTTPS.
  - It is made by a way of its own, and not by the one that makes a key: text that ends in `/`
    is `invalid-key` there, so that such a key is never made by mistake. Text that does not end
    in one `/` after a key is `invalid-key` here.
  - A key is written as its text, and text that is read as a key is read as it is written:
    what ends in `/` as the key of an object that is named as a folder, and anything else as a
    key that is not.
  - A bucket and memory hold such an object as they hold any other: it is read, written, plainly
    and on a condition, copied to and from, and deleted, and a listing has it under its key as
    it is. It is not the object whose key has no `/` at its end, and both may be there.
  - Its prefix is the same text: what lists the object, and what is under it.
  - A directory cannot hold one: see In a directory.
- **What a listing is asked for is a prefix, and not a key:** every key, the keys of a
  directory, or the keys that begin as a name does. It is held to what a key is, but for its
  last part, which may be empty or the beginning of a name, and is not `..`. No object is read or
  written by one. What is not a prefix is `invalid-key`.
- **A store lists what it has under names that are keys,** in the order of their keys as bytes,
  and passes over anything else that is there.
- **The vectors** are in `testdata/vectors/keys.json`: each case is a `text`, whether it is
  taken as a `key`, as a `folder`, which is the key of an object that is named as a folder, or
  as a `prefix`, and `ok` or the code of the error.

### What a store answers

What a store answers is said outright, and not left to be read out of a number or a missing
value:

- **A listing is whole or an error.** What a store lists is every object it has under the
  prefix, or nothing and an error: a bucket gives a listing a page at a time, and a page after
  the first that cannot be had is an error, whatever it failed with, and is not the end of the
  list. Only before anything is listed is there no bucket, or a bucket that forbids a reader
  with no credentials, a listing of nothing.
- **A read that fails part of the way says where it was:** the address of the object it was
  reading, and how many bytes of it had been written to whoever reads, where the store had
  begun to write. So does a read that stops because whoever reads takes no more. What was
  written stays written: a read is taken up again from there, where the object does not
  change.
- **Reading an object that changes** gives one of three: there is none; it is the version that
  is known, and was not read; or it was found, with its version where the store says one.
- **A version that is not said.** A store that does not say which version an object is, as a
  web server that sends no `ETag`, gives the object and no version. Such an object is read each
  time, since nothing says it is as it was. And it is not to be changed: a store that cannot say
  whether an object is still what was read cannot write it without losing what another may have
  written.
- **Writing on a condition** gives one of two: it was written, or the condition did not hold and
  nothing was. It does not say which version the object then is: whoever wants that reads it.
  On the condition that the object is a version, an object that has gone is not written.
- **A version that a store could not have given is one the object is not.** Each kind of store
  gives versions that are written one way, and text that is not written that way is no version
  of any object in it:
  - Writing on the condition that the object is it is a conflict, and nothing is asked of the
    store to find that out.
  - Reading with it as the version that is known reads the object: it is not said to the store.
  - This is so that what a store reads as something else is never said to it: `*`, which S3, Blob
    Storage and a server read as any version at all; no text, which they read as no condition;
    and `0`, which Cloud Storage reads as there being no object.
  - How a version is written:

    | Store | A version is |
    |---|---|
    | S3, Blob Storage, a server | an entity tag: `"…"`, or `W/"…"`, with nothing between the quotes but ASCII from `!` to `~` that is not `"` |
    | Cloud Storage | a generation: a number above zero and no more than 9223372036854775807, in decimal digits alone, with no sign and no zero before it |
    | a directory | `sha512:` and 128 lower case hexadecimal digits |
    | memory | a number above zero, in decimal digits alone |

  - **A bucket and a server are not asked about a version that is not written their way: a
    directory and memory hold a version to nothing.** They have no way of their own to read a
    version as something else, so they turn nothing away beforehand: the version that is given
    is set beside the version the object has, as text, and it is the object's or it is not.
    What comes of it is the same, a conflict, or an object that is read.

  - The vectors are in `testdata/vectors/tags.json`: each case is a `tag`, whether it is taken
    as an `entity-tag` or as a `generation`, and `ok` or `conflict`.
- **The size of an object** is one of three: there is no object; it is so many bytes, which may
  be none; or the object is there and the store does not say how big it is. An object whose
  size is not said is not taken to be empty.
- **Objects are streamed,** by a read that does no more than that: no version is worked out
  for what does not change.
- **An object is read from an offset** to its end, which is how a read that stopped part of the
  way is taken up again. There is an object or there is none, as for any read. An offset at the
  end of the object or past it gives nothing, and the object is there all the same. Nothing
  says the object is still the one the first part was read of: this is for an object that does
  not change.
- **Deleting** an object that is not there is no error.

### Media types

- **An object is written with a media type, or with none:** `application/json`. A bucket keeps
  it as the object's `Content-Type`, and whatever serves the bucket answers with it. It is
  given as it is, and is not checked.
- **An empty media type is none.** Nothing is said to the store, as where none is said, and it
  is none to whoever makes what is said of an object with one. Nothing else is none: a space is
  given as it is. The same is so of an empty `Cache-Control`. The vectors are in
  `testdata/vectors/meta.json`: each case is a `media_type` and a `cache_control`, either of
  which may be none, and what a store that keeps them has of each.
- **A store says the media type of an object as it has it.** There is none where there is no
  object, and none where the store keeps none. For an object that was written with none, S3
  and Blob Storage have one of their own, such as `binary/octet-stream`, and answer that:
  Cloud Storage has none.
- **A directory keeps no media type.** A file has none, and nothing is written beside it to
  say one: every object in a directory has none. Memory keeps the one an object was written
  with.

### How long an object may be kept

- **An object is written with a `Cache-Control`, or with none,** for whatever serves the store:
  `no-cache`. It is whoever writes the object's to say, and nothing is said for it: no store
  takes one from an object's key. It is given as it is, and is not checked.
- **A bucket keeps it** as the object's `Cache-Control`, and whatever serves the bucket answers
  with it. With none, none is set, and the bucket does as it does for an object that has none.
- **A directory keeps none,** and memory keeps the one an object was written with.
- **A store does not say it back:** it is for what serves the store, and not for what reads it.
- **What is written of a package system's objects,** by a library that wants it so, is
  `public, max-age=31536000, immutable` for an object that never changes, as one that has its
  version or its digest in its name, and `no-cache` for one that does. The library says each
  itself.

### Metadata

- **An object is written with metadata, or with none:** names and their values, which whoever
  writes the object says of it. A bucket keeps them with the object, and whatever serves the
  bucket answers with each as a header of the bucket's own. That is how a header that a bucket
  does not send is sent: a rule in what serves the bucket makes it of the header the bucket
  does send.
- **A name** is 1 to 64 lower case ASCII letters, digits and `-`, and begins with a letter:
  `docker-content-digest`. That is what is the same name in every store: S3 keeps a name in
  lower case, and Blob Storage takes letters, digits and `_` alone, so that a `-` is written
  there as `_`, and a name with `_` in it would not be told from one with `-`.
- **A value** is 1 to 1024 bytes of printable ASCII, from the space to `~`, and neither begins
  nor ends with a space: a header's value is given without the spaces around it.
- **Anything else is `invalid-metadata`,** when the object is written and before anything is
  asked of a bucket. Every store says so, and one that keeps no metadata as well. The value is
  not written back in the error.
- **What is said under a name twice** is what was said last.
- **A bucket holds so much of it and no more,** counting every name and value of an object
  together: S3 holds 2 KB. More than a bucket holds is refused by the bucket, as `io`.
- **A store says the metadata of an object as it has it:** there is none where there is no
  object, and it is empty where nothing was said or the store keeps none. A name that another
  wrote, and that is not as a name is here, is given as the bucket has it.
- **A directory keeps none,** and memory keeps what an object was written with.
- **The header a name is answered as,** where the store is served over HTTPS:

  | Store | The name `docker-content-digest` is answered as |
  |---|---|
  | S3 | `x-amz-meta-docker-content-digest` |
  | Google Cloud Storage | `x-goog-meta-docker-content-digest` |
  | Azure Blob Storage | `x-ms-meta-docker_content_digest` |

- **The vectors** are in `testdata/vectors/metadata.json`: each case is a `metadata_name` and
  a `value`, and `ok` or the code of the error.

### Copies

- **A copy is made by the store:** the object under one key is copied to another key of the
  same store, and its bytes do not pass through whoever asks. Whatever is under the other key
  is written over.
- **The copy has the media type** of the object it is a copy of, its metadata, and in a bucket
  its `Cache-Control`.
- **Of an object that is not there, there is no copy:** that is said, and is no error, and what
  is under the other key stays as it was.
- **An object that is copied to its own key** is as it was, and what is said is whether it is
  there.
- **A copy is a write,** and needs what a write needs: with no credentials it is
  `no-credentials`.

### Errors

Every error has a code, which does not change. What is written of an error is for a person, and
may.

| Code | Meaning |
|---|---|
| `invalid-store` | where a store is said to be is not somewhere one can be: a URL of another kind, one with a user, a query or a fragment, a bucket that does not exist, or a kind of store the program was built without |
| `invalid-key` | text is not the key of an object, or not what keys begin with |
| `access-denied` | a store refused what was asked of it: whoever asks may not, or has credentials that cannot be used, or has credentials that could not be got |
| `no-credentials` | something was asked that needs credentials, and the machine has none: a store that is read as anybody may read it is not written |
| `invalid-metadata` | what is said of an object when it is written has a name or a value that no store keeps as it is given |
| `unsupported` | a store cannot do what was asked of it, whoever asks: a directory cannot hold an object that is named as a folder, nor one under a name it keeps for itself |
| `io` | reading or writing failed; the message names what it was at: a file, a directory or the address of an object |

A URL that has a user in it is not written back in an error, since the user may be a secret.

### Credentials that are not there, and credentials that cannot be got

A bucket is used with what the machine has for credentials, where none are given. What the
machine has is one of three, and they are not taken for each other:

- **None.** Nothing on the machine says who asks: nothing in its environment, no file, and no
  metadata service that gives it an account. The store is read as anybody may read it, and
  writing is `no-credentials`. A machine with none is not made to wait for long to find that
  out, and it is no error: what is public is read from anywhere.
- **Credentials.** The store is used with them.
- **Credentials that cannot be got, or cannot be used:** `access-denied`, when the store is
  made. Something says that the machine has credentials, and they could not be had: a profile
  that is named and is not there, a role that cannot be taken, a token that has run out and
  cannot be renewed, a metadata service that answers that it cannot say now. The store is not
  read as anybody may read it, because to a reader with no credentials a bucket that forbids
  is a bucket with nothing in it, and a failure that passes would read as an object that is
  not there.

What says that a machine has credentials is said under each store. Where a store's client does
not tell the two apart, that is said there too: a metadata service that cannot be reached at
all, with nothing on the machine that names it, is a machine that is not in that cloud, and has
none.

Credentials that stop being good while a store is used, as a token that cannot be renewed, are
`access-denied` from what was asked then, with why.

### Where a store is

A store is named by a URL, whose scheme says what it is kept in:

- `s3://bucket/path`: a bucket of S3.
- `gs://bucket/path`: a bucket of Google Cloud Storage, written as Google's own tools write
  one.
- `az://account/container/path`: a container of Azure Blob Storage, after the storage account
  it is in.
- `https://host/path`: a server, which is read and not written. `http://` is taken for
  `localhost`, `127.0.0.1` and `::1` alone.
- `file:///path`, with no host or `localhost`: a directory. A user, a query, a fragment, a
  space or a control character in it is `invalid-store`, and so is another host: a directory on
  another machine. The path is taken as it is written, and nothing in it is decoded.
- **What has no `://` in it is the path of a directory,** as it is written.

Anything else is `invalid-store`: another scheme, no host or bucket, or what a store of that kind
does not take. So is a store of a kind the program was built without, and the error names the
feature that has it. A server is opened to be read only: opening one to be written is
`invalid-store`.

The path is the store's root. An object's key follows it, after a `/`. Empty parts of the path
of a bucket are left out, so that `s3://bucket//a/` is `s3://bucket/a`.

**Where a store is is worked out from the text of its URL alone.** Nothing is opened, and
nothing is asked of anything, to say what kind of store a URL names and what its parts are, so
that the same text is the same place in every implementation, and in a program that was built
without that kind of store. A URL that names no store is `invalid-store` for that, whatever the
program was built with. What a URL gives:

| Kind | Its parts |
|---|---|
| a directory | the `path`: of `file://`, what follows the host, and of what has no `://`, all of it, as it is written |
| a server | the `root`: the URL without the `/`s at its end |
| S3, Cloud Storage | the `bucket`, and the `prefix`: what every key begins with there, which is empty, or the parts of the path that are not empty with a `/` after each |
| Blob Storage | the `account`, the `container`, and the `prefix` |

- A scheme is in lower case: `S3://` is no kind of store.
- What has a scheme and no `://`, like `s3:bucket`, is a path.
- The vectors are in `testdata/vectors/urls.json`: each case is a `url`, and the kind of store
  and its parts, or the code of the error. A case with `unsaid` has that text in its URL, and
  the error does not say it back.

A store that is opened by its URL is used with what the machine has for credentials, and a
server is read without saying who reads.

### In a directory

- **An object is a file** at the store's root, `/` and its key. The directories above it are
  made when it is written. The root need not be there: a store whose directory is not there has
  no objects.
- **An object is written whole or not at all:** to a file beside where it goes, which is
  synced and then renamed over it. It is readable by everybody and writable by its owner.
- **The version of an object** is `sha512:` and the SHA-512 of its bytes, as 128 lower case
  hexadecimal digits.
- **A directory keeps some names for itself:** a name that begins `.ostore-`, and the name
  `.lock`. A file or a directory of such a name is the store's own, and is never an object.
  - `.lock` is the file that writers on a condition lock, one in each directory. It is the
    name it has always been, so that every writer of a directory locks the same file, whichever
    implementation it is and whichever version, and they may write to one directory at once.
  - `.ostore-tmp-` and six letters and digits is the file an object is written to before it
    takes its name. One that a writer left when it was stopped stays, and is no object.
  - A key with a part that is such a name is a key all the same, and a bucket takes it. A
    directory cannot hold an object under it: there is none to read, its size and its metadata
    say that there is none, none is listed, and deleting one is no error and deletes nothing.
    Writing one, plainly or on a condition, and copying to one, is `unsupported`, as it is of
    an object that is named as a folder: the key is sound, and it is the store that cannot.
- **A write on a condition** takes a lock on the file `.lock` in the object's directory,
  checks the condition, and writes the object, before it lets the lock go.
  - The file is `.lock` in the directory the object's file is in: of the key `a/b/c`, the file
    `a/b/.lock` under the store's root, and of a key of one part, `.lock` in the root. The
    directory is made first if it is not there. The file is made if it is not there, empty, and
    is opened to write without being emptied. Nothing is written to it, and it is left where
    it is afterwards.
  - The lock is the one `flock` gives with `LOCK_EX` on Unix, and `LockFileEx` with
    `LOCKFILE_EXCLUSIVE_LOCK` on Windows: on the whole file, for one holder alone, and waited
    for as long as another holds it. It is not the lock `fcntl` gives on a range of bytes,
    which on Linux is another lock, and holders of the one do not keep out holders of the
    other.
  - It is held from before the condition is checked until the object has taken its name, or
    until it is known that the condition does not hold, and is let go when the file is closed.
  - A write on no condition, a copy and a delete take no lock.
- **A copy** is a write of the bytes of the file that was found.
- **A listing** walks the directory the prefix is in, and not the whole of the store. A file
  that has gone between being found and being looked at is passed over, and is no error.
- **A directory cannot hold both `a` and `a/b`, which a bucket can.** A name is a file's or a
  directory's and not both. What is asked of the one that is not there is answered as a bucket
  answers where there is no object, and writing it is `io`:
  - **Under what is a file there is nothing.** Where a part of a key, or of a prefix, is a
    file and not a directory, there is no object under it: reading says that there is none, a
    listing is empty, and deleting is no error.
  - **What is a directory is no object.** Where a key is the name of a directory, as `a` is
    once `a/b` is written, there is no object under it: reading it, reading it from an offset,
    its version, its size, its media type and its metadata say that there is none, and of it
    there is none to copy. Deleting it is no error, and removes nothing: a directory is never
    removed, whether or not it has anything in it.
  - **Writing an object where the other is is `io`,** plainly, on a condition, whatever the
    condition, and as a copy: under what is a file, and where a directory is. Nothing is
    changed.
- **An object that is named as a folder cannot be held:** its name is a directory's. There is
  none to read: reading one, its size and its media type say that there is none, and deleting
  one is no error. Writing one, plainly or on a condition, and copying to one, is `unsupported`,
  and nothing is made. Of one there is none to copy.

### Over HTTPS

A store can be read over HTTPS, and not written. This is how what is public is read: it is kept
in a directory or a bucket, and served by whatever serves that.

- **The URL** of a store is `https://`, a host and a path, which is the store's root. An
  object's URL is the root, `/` and its key, written as the path of a URL. A URL with a user, a query or a fragment is
  `invalid-store`: a credential is not given in a URL. So is one that is not `https`, but for
  `http` to `localhost`, `127.0.0.1` and `::1`, where nobody is between to listen.
- **A key is written as the path of a URL** so that it asks for the object under that key and
  for no other: `a/b?c` is not the object `a/b`.
  - The `/` between its parts stays, and so does the `/` at the end of the key of an object that
    is named as a folder: `v2/` is asked for as `v2/`.
  - Written as they are: the letters `A` to `Z` and `a` to `z`, the digits, and
    `-` `.` `_` `~` `!` `$` `&` `'` `(` `)` `*` `,` `;` `=` `:` `@`. So `sha256:0a1b` is asked
    for as it is written.
  - Every other byte is written as `%` and two upper case hexadecimal digits. That is `%`, `?`,
    `#`, the space, and `+`, which what serves a bucket may read as a space; `"` `<` `>` `[` `]`
    `^` `` ` `` `{` `|` `}`; control characters; and every byte of a character that is not
    ASCII, as it is in UTF-8.
  - The store's root is sent as it was given, and is not written again.
  - The vectors are in `testdata/vectors/key_urls.json`: each case is a `key` and the `path` it
    is asked for as, after the root and a `/`.
- **A server is who the machine's certificates say it is:** the ones the operating system
  trusts, with what its administrator has added and taken away. `SSL_CERT_FILE` and
  `SSL_CERT_DIR` say where they are if they are not where they usually are. A machine that has
  none, such as a bare container, uses the list that comes with the program. That is only for a
  machine with no list of its own: a server the machine's list does not vouch for is refused.
  The certificates are read only for `https`, and not for a server of this machine's own over
  `http`.
- **A reader may say who it is,** with a name and a password or with a token, in the
  `Authorization` header as `Basic` or `Bearer`. A credential is given to what reads, and is
  not looked up here.
- **Where a server sends a reader on, the reader goes:** an answer of `301`, `302`, `303`,
  `307` or `308`, with a `Location`.
  - No other answer sends a reader on. One of those five with no `Location`, or an empty one,
    is `io`. Any other answer that begins with a 3, but for `304`, is `io`, whether or not it
    has a `Location`: `300` and `305` are not followed.
  - A reader is sent on ten times at most for one request. The eleventh is `io`.
  - **Where it is sent** is the `Location`, read against the URL that was asked: a whole URL;
    `//`, a host and a path, with the scheme that was asked; a path from the root of the host;
    or a path beside the one that was asked. The `.` and `..` parts of a path are taken out, and
    what follows a `#` is left off. Nothing else of it is changed. A `Location` that is not
    `http` or `https`, that names no host, or that has a user in it is `io`.
  - From `https` a reader goes on to `https` alone: being sent on to `http` is `io`. A store at
    `http`, which is this machine's own, may be sent on to either.
  - **Who the reader is is said again at the same place, and nowhere else.** `Authorization`
    is in a request that follows where a server sent the reader only where the scheme, the host
    and the port are those of the store's own URL, which is what the credentials were given
    for.
    - A host is the same whatever case it is written in. A port that is not written is the
      scheme's own: 443 for `https`, and 80 for `http`.
    - Another host is another place, and so is a host under the same name, another port, and
      another scheme.
    - Once it is not said, it is not said again for that request, though the reader is sent
      back to where it began: what sent it back was not the store. The next request says it
      again.
    - Why: a server that wants to know who reads, and sends a reader from `/v2` to `/v2/`, is
      read, as it must be. And a credential goes to nothing but what it was given for: a
      server at another port of a host is another program, which may be anybody's, and a host
      under the same name may be too.
  - What else the request said is said again wherever it goes: the part that is asked for,
    and the version that is known. A request for what there is of an object, `HEAD`, stays one,
    and a request for an object stays one.
  - The vectors are in `testdata/vectors/redirects.json`: each case is the `url` a request is
    made to and what it is answered in turn, each a `status` and a `location`, and the
    `requests` that are made, each a `url` and whether it has the reader's `credentials`, or
    the code of the error.
- **The version of an object** is the `ETag` the server answers, where it is written as an
  entity tag is, without the spaces around it. It is asked for again with `If-None-Match`, and
  `304` is an object that has not changed. A server that answers no `ETag`, or one that is not
  written as an entity tag is, is read each time: its objects have no version.
- **`304` is an answer to a version that was said.** Where no `If-None-Match` was sent, because
  no version is known or because the one that is known is not written as an entity tag is, and
  for a part of an object, for its size, its media type and its metadata, `304` is `io`: there
  is nothing the object has not changed from.
- **What a server answers:** `200` is the object. `404` and `410` are no object. `403` is no
  object to a reader that has not said who it is, since that is what serves a bucket answers
  for a key that is not there, and `access-denied` to one that has. `401` is `access-denied`.
  Anything else is `io`.
- **An object is read from an offset** with `Range: bytes=N-`. `206` is the part, and its
  `Content-Range` must say that it begins at the offset: another part is `io`. `416` is an
  object that ends at the offset or before it. `200` is a server that gives no parts: the whole
  object is read, and what is before the offset is left out. An offset of 0 is a plain read.
- **The media type** is the `Content-Type` the server answers to `HEAD`.
- **The metadata** is what the server answers to `HEAD` as the headers a bucket answers its
  metadata with: `x-amz-meta-<name>`, `x-goog-meta-<name>` and `x-ms-meta-<name>`, each without
  what it begins with, since which kind of bucket is behind a server is not known. A name is in
  lower case, whatever case the header was sent in. In a name from `x-ms-meta-`, each `_` is a
  `-`. What serves a bucket may leave these headers out, and then an object has none.
  - **A name that more than one header gives is given once.** The headers that begin
    `x-amz-meta-` are taken first, then `x-goog-meta-`, then `x-ms-meta-`, and among those that
    begin the same, in the order of their names as bytes, in lower case: so `x-ms-meta-a-b` is
    before `x-ms-meta-a_b`. The first that gives a name is the one whose value it has. The
    order the headers were sent in says nothing: not every client of HTTP keeps it.
  - **Of a header that is sent twice,** the first value is taken.
  - **A value that is not text is passed over:** one with a byte that is not printable ASCII,
    from the space to `~`, or a tab. A name whose first header is passed over has the value of
    the next that gives it, and is none if there is no other.
  - **The spaces and tabs around a value are left off,** and a value that is then empty is
    given as empty.
  - A header that begins as one of the three and has nothing after it gives no name.
  - The vectors are in `testdata/vectors/http_metadata.json`: each case is the `headers` that
    are answered, each a name and a value in the order they are sent, and the `metadata` that
    they are.
- **The size** is the `Content-Length` the server answers to `HEAD`. Without one, the size is
  not said.
- **How long is waited:** 15 seconds to reach a server, 60 for it to begin its answer, and 60
  for each part of the answer.

### In an S3 bucket

A store can be kept in a bucket of AWS's S3, and read and written there.

- **The URL** of a store is `s3://`, the bucket and a path, which is the store's root. A URL
  with a user, a query or a fragment is `invalid-store`. Nothing about the bucket is
  configured: its region is asked of S3 each time a store is made, and there is no endpoint to
  set. A bucket that does not exist is `invalid-store`.
- **Credentials** are what the machine has, or a named profile, or keys, and are given to what
  uses the bucket. With what the machine has:
  - A machine with none reads as anybody may, and writing is `no-credentials`.
  - A machine with credentials that cannot be used, such as ones that have run out, is
    `access-denied`. They are not taken for none.
  - **What AWS's client finds none in,** it finds none in: the environment, the profile, a web
    identity, the container's credentials, and the metadata service of a machine at AWS. What
    it says could not be had, a role that cannot be taken, a token that cannot be renewed, a
    metadata service that answers with an error, is `access-denied`.
  - **What says that the machine has credentials,** where the client finds none: any of
    `AWS_PROFILE`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`,
    `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`, `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` and
    `AWS_CONTAINER_CREDENTIALS_FULL_URI`, set and not empty. The client takes a profile that
    is named and is not there, and half of a pair of keys, for none: here that is
    `access-denied`, and the error names what was set.
  - **What is not told apart:** a metadata service that cannot be reached at all is, to the
    client, a machine that is not at AWS. A machine at AWS whose metadata service does not
    answer, and that has nothing else, is read as having none.
- **The version of an object** is its `ETag`. An object is written with `If-None-Match: *` on
  the condition that there is none and `If-Match` on the condition that it is a version, and S3
  refuses the write if that does not hold: `412`, or `409` where another write of the object
  was under way, or `404` where the object has gone.
- **A bucket that is gone is not a condition that did not hold.** A write on a condition that
  S3 answers `404` to with the code `NoSuchBucket` is `io`, and names the bucket. So is any
  `404` where the condition is that there is no object: there is none to be gone. Nothing will
  make such a condition hold, and it is not answered as one that may hold the next time.
- **What S3 answers:** `404` is no object. `403` is no object to a reader with no credentials,
  since that is what S3 answers for a key that is not there to one who may not list the bucket,
  and `access-denied` to one with credentials. So a reader with credentials needs to be allowed
  to list the bucket as well as to get its objects.
- **What may be needed:** to read, getting objects and listing the bucket. To write, also
  putting and deleting objects.
- **An object larger than 64 MiB** is written in parts of 32 MiB. If that fails, what was sent
  is aborted.
- **An object that is written in parts is written on a condition as any other is.** The
  condition is said when the parts are made one object, with the same `If-None-Match: *` or
  `If-Match`, and S3 holds the whole to it. Whether it holds is asked before the parts are
  sent, so that one that does not is not sent them to find that out. Where it does not hold by
  the end, what was sent is aborted, and that is a conflict. Where the object is not found
  before the parts are sent, on the condition that it is a version, the bucket is asked
  whether it is there: one that is not is `io`, as it is for an object in one request.
- **The media type** is the object's `Content-Type`.
- **An object is read from an offset** with `Range: bytes=N-`, and `416` is an object that ends
  at the offset or before it.
- **A copy** is made by S3, in one request, which keeps what is said of the object. An object
  larger than 5 GiB is copied in parts of 1 GiB, each of the version that was found, and its
  `Content-Type` and `Cache-Control` are said again. Whether there is an object to copy is asked
  first.
- **The `Cache-Control`** that was said is the object's, and S3 has none for an object that
  was written with none.
- **Metadata** is the object's user-defined metadata, each name as it is. S3 answers a name as
  the header `x-amz-meta-<name>`, and so does what serves the bucket. It is said when an object
  is written in one request, on a condition, and in parts. A copy in one request keeps it, and
  for a copy in parts it is said again. S3 holds 2 KB of it for an object, counting the bytes
  of every name and value.

### In a container of Azure Blob Storage

A store can be kept in a container of Azure Blob Storage, and read and written there: it is the
store an S3 bucket is, with the same objects under the same keys.

- **The URL** of a store is `az://`, the storage account, the container and a path, which is
  the store's root: `az://account/container/path`. Azure has one name more than a bucket has,
  and both are in the URL, so that nothing about the store is configured and one address is one
  store on every machine.
  - The account is 3 to 24 lower case letters and digits, and the container 3 to 63 lower case
    letters, digits and single hyphens, as Azure has them, or `$web` or `$root`. Anything else
    is `invalid-store`: the account becomes the name of a host, and is held to what one can be.
  - A URL with a user, a query or a fragment is `invalid-store`, and so are the other ways a
    container is written: `https://account.blob.core.windows.net/…`, which is read as any
    server is and is not written, `abfss://` and `azure://`.
  - Other tools that write `az://` put the container first and take the account from the
    environment. Here the account is first.
  - It is served at `https://account.blob.core.windows.net/container/path`.
- **Credentials** are what the machine has, or a service principal's secret, and are given to
  what uses the container. What the machine has is looked for in this order, and the first
  that is there is used:
  1. a service principal in `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and `AZURE_CLIENT_SECRET`;
  2. a workload identity, which `AZURE_FEDERATED_TOKEN_FILE` says there is;
  3. the managed identity of a service of Azure's, which `IDENTITY_ENDPOINT` or `MSI_ENDPOINT`
     says there is;
  4. what `az login` set up, where it names a subscription;
  5. the managed identity of a machine at Azure, which is asked for and waited for briefly.
  - A machine with none of them reads as anybody may, and writing is `no-credentials`.
  - A machine with credentials that cannot be used is `access-denied`. They are not taken for
    none. Each of the first four says that the machine has credentials: one of them that is
    there and cannot be made good is `access-denied`.
  - **The identity of a machine** is asked of its metadata service for three seconds. One
    that answers `408`, `410`, `429` or `5xx` has an identity and cannot give a token now:
    `access-denied`. One that answers `400` says that the machine has no identity, and it has
    none. Anything else that answers is not Azure's, whose address another cloud's metadata
    service has too, and the machine has none.
  - **What is not told apart:** a metadata service that does not answer in that time is a
    machine that is not at Azure. A machine at Azure whose metadata service does not answer,
    and that has nothing else, is read as having none.
  - **Credentials that fail while a store is used** are `access-denied` with what Microsoft
    answered, which has no token and no secret in it.
  - Whoever writes needs the role "Storage Blob Data Contributor" on the container: being the
    owner of the storage account does not give it.
- **The version of an object** is its ETag. An object is written on the condition that there is
  none, or that it has the ETag that was read, and Blob Storage refuses the write if that does
  not hold.
- **A container that is gone is not a condition that did not hold.** A write on a condition
  that Blob Storage answers `404` to with the code `ContainerNotFound` is `io`. So is any `404`
  where the condition is that there is no object. A `404` with another code, on the condition
  that the object is a version, is the object that has gone: a conflict.
- **An object that is large is written on a condition as any other is:** Microsoft's client
  sends it in blocks, and says the condition when the blocks are made one blob.
- **What Blob Storage answers:** not found is no object. Denied is no object to a reader with
  no credentials, and `access-denied` to one with credentials. A write or a delete on no
  condition that Blob Storage refuses as if a condition had not held, `409` or `412`, as of a
  blob that is leased, is `io`: nothing was done, and that is said. So is a read, a size, or a
  listing that it refuses so, to a reader with credentials: it is not taken for there being no
  object. To a reader with none it is no object, as what is denied is.
- **The media type** is the blob's `Content-Type`.
- **An object is read from an offset** as a range of the blob, and `416` is an object that ends
  at the offset or before it.
- **A copy** is made by Blob Storage, from the address of the object in the same container,
  which keeps what is said of the object. Whether there is an object to copy is asked first.
  Blob Storage may answer before the copy is made: it is then asked every half second whether
  it has finished, for ten minutes at most, and a copy that failed or did not finish is `io`.
  Until it has finished, the object under the other key is there and is not yet whole.
- **The `Cache-Control`** that was said is the blob's, and it has none where none was said.
- **Metadata** is the blob's metadata. Blob Storage takes letters, digits and `_` in a name,
  and no `-`: each `-` of a name is written `_`, and each `_` of a name that is read is a `-`,
  so that the name that was written is the one that is read. A name is read in lower case: Blob
  Storage gives it in the case it was written in, and takes it in any. Blob Storage answers the
  name `docker-content-digest` as the header `x-ms-meta-docker_content_digest`, and a rule in
  what serves the container is written against that. A copy keeps it. The vectors are
  in `testdata/vectors/azure_metadata.json`: each case is a name as it is `written`, with the
  header it is answered as, or a header as it is `read`, with the name it is.

### In a bucket of Google Cloud Storage

A store can be kept in a bucket of Google Cloud Storage, and read and written there: it is the
store an S3 bucket is, with the same objects under the same keys.

- **The URL** of a store is `gs://`, the bucket and a path, which is the store's root. A URL
  with a user, a query or a fragment is `invalid-store`, and so is `gcs://`: the scheme is the
  one Google's tools write. Nothing about the bucket is configured, and where it is is not
  asked.
- **Credentials** are what the machine has, or the key of a service account, and are given to
  what uses the bucket. What the machine has is what Google's tools find: the file
  `GOOGLE_APPLICATION_CREDENTIALS` names, what `gcloud` set up for applications, a workload
  identity, or the account of a machine that runs at Google.
  - A machine with none reads as anybody may, and writing is `no-credentials`. One has none
    where no file says who is asking and nothing answers for an account of the machine's own.
  - A machine with credentials that cannot be used is `access-denied`. They are not taken for
    none. A file that says who is asking, and cannot be used, is `access-denied`.
  - **The account of a machine** is asked of its metadata service for three seconds, where no
    file says who is asking. One that answers `408`, `429` or `5xx` has an account and cannot
    give a token now: `access-denied`. One that answers `404`, or anything else, says that the
    machine has no account, and it has none.
  - **What says that the machine has a metadata service:** `GCE_METADATA_HOST`, set and not
    empty, which is where Google's client then asks. With it, a service that does not answer,
    or cannot be reached, is `access-denied`.
  - **What is not told apart:** without it, a metadata service that does not answer or cannot
    be reached is a machine that is not at Google. A machine at Google whose metadata service
    does not answer, and that has nothing else, is read as having none.
  - **Credentials that fail while a store is used** are `access-denied` with what Google's
    client says of it, which has no token in it.
- **The version of an object** is its generation, the number Cloud Storage gives each version
  of an object, written as a decimal number. An object is written on the condition that there
  is none, or that it is the generation that was read, and Cloud Storage refuses the write if
  that does not hold. A version that is not a number above zero is one the object is not, and
  Cloud Storage is not asked: it reads the generation 0 as there being no object.
- **A bucket that is gone is not a condition that did not hold.** A write on a condition that
  Cloud Storage answers as not found is `io`, whatever the condition: what is not found is the
  bucket. An object that is not there, on the condition that it is a generation, is answered
  as a condition that did not hold, and that is the conflict: so is one that never was, and
  one that has gone since it was read. On the condition that there is no object, there is none
  to be gone.
- **An object that is large is written on a condition as any other is:** the condition is
  part of the one write that Google's client sends in parts.
- **What Cloud Storage answers:** not found is no object. Denied is no object to a reader with
  no credentials, and `access-denied` to one with credentials. A read, a size or a listing that
  Cloud Storage refuses as if a condition had not held is `io` to a reader with credentials,
  and no object to one with none. A write or a delete on no
  condition that Cloud Storage refuses as if a condition had not held is `io`: nothing was
  done, and that is said.
- **What may be needed:** to read, getting objects and listing them. To write, also creating
  and deleting objects.
- **An object that is large** is sent in parts by Google's client, which takes up where it was
  if a part fails.
- **The media type** is the object's `Content-Type`.
- **An object is read from an offset** as a range of the object, and `416` is an object that
  ends at the offset or before it.
- **A copy** is made by Cloud Storage, by rewriting the object under the other key, which keeps
  what is said of the object. A large object is rewritten over more than one request, and the
  copy is there when the last is done.
- **The `Cache-Control`** that was said is the object's, and it has none where none was said.
- **Metadata** is the object's custom metadata, each name as it is. Cloud Storage answers a
  name as the header `x-goog-meta-<name>`. A copy keeps it.

### What is fixed

Nothing about a bucket is configured, and so where a bucket is reached is fixed. That is a
limit, and is stated as one:

- **S3 is AWS's, in the partition that `s3.amazonaws.com` is in.** The region of a bucket is
  asked there. A bucket in another partition, as the ones of China and of the United States'
  government are, is not found, and neither is a store that speaks S3's protocol and is not
  S3.
- **Blob Storage is Azure's public cloud:** a container is at
  `account.blob.core.windows.net`. A storage account of another of Azure's clouds is not
  reached.
- **Cloud Storage is Google's own,** at the address its client has.

### Calling a store

- **A store is called and answers:** nothing of it is asynchronous. The clients of S3, Cloud
  Storage and Blob Storage are, and each store drives its own on a runtime of its own.
- **A store in a bucket is not to be called on a thread that is running asynchronous tasks:** a
  runtime is not driven from inside another. A program that is asynchronous calls it from a
  thread for what blocks.
- **Nothing a store does has a deadline of its own.** What is waited for is what is said under
  each store, and no more: how long a server is waited for, how long credentials are asked
  for, how long a copy in Blob Storage is asked after, and what the client of each bucket
  waits and tries again by itself. An object is as large as it is, and reading or writing one
  takes as long as it takes.
- **An implementation in a language that has a way to stop what was asked gives it:** every
  operation of a store takes what stops it, and one that is stopped leaves what an operation
  that failed leaves. This one has none: what calls a store and wants to wait no longer does
  so from a thread of its own.
