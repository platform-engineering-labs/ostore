//! What a store is, and the two that are always there: one in a directory,
//! and one in memory.
//!
//! A store holds objects under keys: paths from the store's root, with `/`
//! between their parts.
//!
//! Most objects are written once and never again: what has its version or
//! its digest in its name does not change. Those are read and written
//! plainly. For an object that changes, a store says which version it has, as
//! a [`Tag`], so that an object that has not changed is not fetched again,
//! and so that it is written only if it is as it was read. That is what lets
//! two writers change a store without a lock that both must hold.

use crate::key::{ObjectKey, Prefix};
use crate::{Error, Result, error::io_at};
use sha2::{Digest, Sha512};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

/// Which version of an object a store has. Two tags of one object are equal
/// only if its contents are the same.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tag(pub String);

impl Tag {
    /// Whether it is written as an entity tag is, which is the version that
    /// S3, Blob Storage and a server give: `"…"`, or `W/"…"`, with nothing
    /// between the quotes but ASCII from `!` to `~` that is not `"`.
    ///
    /// A tag that is not, such a store could not have given: `*`, which a
    /// server reads as any version at all, and an empty one, which it reads
    /// as no condition, are not tags.
    pub fn is_entity_tag(&self) -> bool {
        let quoted = self.0.strip_prefix("W/").unwrap_or(&self.0);
        quoted.len() >= 2
            && quoted.starts_with('"')
            && quoted.ends_with('"')
            && quoted[1..quoted.len() - 1]
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b'"')
    }

    /// The generation it is, if it is written as one is, which is the
    /// version that Cloud Storage gives: a number above zero, in decimal
    /// digits alone, with no sign and no zero before it, and no more than
    /// 9223372036854775807.
    ///
    /// A tag that is not, Cloud Storage could not have given: `0` is what
    /// it reads as there being no object.
    pub fn generation(&self) -> Option<i64> {
        let digits = !self.0.is_empty()
            && !self.0.starts_with('0')
            && self.0.bytes().all(|b| b.is_ascii_digit());
        match digits {
            true => self.0.parse().ok(),
            false => None,
        }
    }
}

impl std::fmt::Display for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What reading an object that changes gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got {
    /// There is no object under the key.
    Missing,
    /// The object is the version that is known, and was not read.
    Unchanged,
    /// The object was read, and this is its version, where the store says
    /// one. Without one, there is no telling it from the next version: it
    /// is read each time, and is not written on a condition.
    Found(Option<Tag>),
}

/// What writing an object on a condition did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrote {
    /// The condition held, and the object was written.
    Written,
    /// The condition did not hold, and nothing was written.
    Conflict,
}

/// The size of an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    /// There is no object under the key.
    Missing,
    /// The object is there, and is this many bytes: which may be none.
    Known(u64),
    /// The object is there, and the store does not say how big it is.
    Unknown,
}

/// The condition an object that changes is written on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum When {
    /// Only if there is no object under the key.
    Absent,
    /// Only if the object under the key is this version.
    Is(Tag),
}

/// What is said of an object when it is written, besides its contents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Meta {
    /// What kind of thing the object is, as a media type:
    /// `application/json`. A bucket keeps it as the object's `Content-Type`,
    /// and whatever serves the bucket answers with it.
    ///
    /// An empty one is the same as none: nothing is said to the store.
    pub media_type: Option<String>,
    /// How long whatever serves the object may keep it, as a
    /// `Cache-Control`: `no-cache`. A bucket keeps it as the object's
    /// `Cache-Control`, and whatever serves the bucket answers with it.
    /// With none, none is set, and the bucket does as it does for an object
    /// that has none. An empty one is the same as none.
    pub cache_control: Option<String>,
    /// What whoever writes the object says of it besides: names and their
    /// values, which a bucket keeps with the object and whatever serves the
    /// bucket answers with, each as a header of the bucket's own:
    /// `x-amz-meta-<name>` from S3.
    ///
    /// A name is 1 to 64 lower case ASCII letters, digits and `-`, and
    /// begins with a letter. A value is 1 to 1024 bytes of printable ASCII,
    /// and neither begins nor ends with a space. That is what every store
    /// keeps as it is given: [`Meta::check`].
    pub metadata: BTreeMap<String, String>,
}

/// The longest a name of metadata is, and the longest a value, in bytes.
const NAME_AT_MOST: usize = 64;
const VALUE_AT_MOST: usize = 1024;

impl Meta {
    /// Nothing is said of the object: the store keeps what it keeps for one
    /// whose media type is not said.
    pub fn none() -> Meta {
        Meta::default()
    }

    /// The object is of the media type `media_type`. An empty one is none.
    pub fn of(media_type: impl Into<String>) -> Meta {
        Meta {
            media_type: Some(media_type.into()).filter(|said| !said.is_empty()),
            ..Meta::default()
        }
    }

    /// The media type that is said, where one is: an empty one is none, and
    /// no store is given it.
    pub(crate) fn media(&self) -> Option<String> {
        self.media_type.clone().filter(|said| !said.is_empty())
    }

    /// The `Cache-Control` that is said, where one is: an empty one is
    /// none, and no store is given it.
    pub(crate) fn cache(&self) -> Option<String> {
        self.cache_control.clone().filter(|said| !said.is_empty())
    }

    /// The same, with the `Cache-Control` `value`, where an empty one is
    /// none:
    /// `Meta::of("application/json").cache_control("no-cache")`.
    pub fn cache_control(mut self, value: impl Into<String>) -> Meta {
        self.cache_control = Some(value.into()).filter(|said| !said.is_empty());
        self
    }

    /// The same, with `value` said of the object under `name`:
    /// `Meta::none().with("docker-content-digest", "sha256:0a1b")`. What is
    /// said under a name twice is what was said last. A name or a value
    /// that no store keeps is refused when the object is written, and not
    /// here.
    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Meta {
        self.metadata.insert(name.into(), value.into());
        self
    }

    /// Whether every store keeps what is said here as it is given. Every
    /// store asks this before it writes, and before it asks anything of a
    /// bucket.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidMetadata`] for a name that is not 1 to 64 lower case
    /// ASCII letters, digits and `-`, beginning with a letter, and for a
    /// value that is not 1 to 1024 bytes of printable ASCII, or that begins
    /// or ends with a space.
    pub fn check(&self) -> Result<()> {
        for (name, value) in &self.metadata {
            let named = (1..=NAME_AT_MOST).contains(&name.len())
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !named {
                return Err(Error::InvalidMetadata(format!(
                    "the name {name:?} is not 1 to 64 lower case letters, digits and hyphens, \
                     beginning with a letter"
                )));
            }
            // A header's value is given without the spaces around it, so a
            // value that has them would not be kept as it was given.
            let valued = (1..=VALUE_AT_MOST).contains(&value.len())
                && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
                && !value.starts_with(' ')
                && !value.ends_with(' ');
            if !valued {
                // a value may be a secret, and may be long: it is not said back
                return Err(Error::InvalidMetadata(format!(
                    "the value of {name:?} is not 1 to 1024 bytes of printable ASCII with no \
                     space at its beginning or end"
                )));
            }
        }
        Ok(())
    }
}

/// An object as a listing has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub key: ObjectKey,
    pub size: u64,
    /// When it was last written.
    pub modified: SystemTime,
}

/// A store that is read.
pub trait Source {
    /// Write the object under `key` to `to`. Returns whether there is one.
    fn read(&self, key: &ObjectKey, to: &mut dyn Write) -> Result<bool>;

    /// Write the object under `key` to `to`, from its byte `offset` to its
    /// end. Returns whether there is one. An offset at or past the end of
    /// the object writes nothing, and the object is there all the same.
    ///
    /// This is how a read that stopped part of the way is taken up again.
    /// Nothing says the object is still the one the first part was read of:
    /// it is for an object that does not change.
    fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn Write) -> Result<bool>;

    /// Write the object under `key` to `to`, and say which version it is.
    /// With `known`, an object that is that version is not read. This is for
    /// an object that changes. One that does not is read with
    /// [`Source::read`], which does no more than stream it.
    fn read_versioned(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        to: &mut dyn Write,
    ) -> Result<Got>;

    /// Whether there is an object under `key`, and its size.
    fn size(&self, key: &ObjectKey) -> Result<Size>;

    /// The media type of the object under `key`, as the store has it. There
    /// is none where there is no object, and none where the store keeps
    /// none: a directory does not. A bucket may answer one of its own for an
    /// object that was written with none.
    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>>;

    /// What was said of the object under `key` when it was written, as
    /// names and their values: [`Meta::metadata`]. There is none where there
    /// is no object, and an empty map where nothing was said or the store
    /// keeps none: a directory does not.
    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>>;
}

/// A store that is read and written.
pub trait Store: Source {
    /// Write the file at `from` under `key`, whatever is there.
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()>;

    /// Write the file at `from` under `key` if `when` holds, and say
    /// whether it did. This is for an object that changes. The version it
    /// then is is not said: whoever wants it reads it.
    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote>;

    /// Copy the object under `from` to `to`, whatever is there, and say
    /// whether there was one to copy. The copy is made by the store: its
    /// bytes do not pass through whoever asks. It has the media type, the
    /// `Cache-Control` and the metadata of the object it is a copy of. Copying an object to its own key changes
    /// nothing.
    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool>;

    /// Delete the object under `key`. One that is not there is no error.
    fn delete(&self, key: &ObjectKey) -> Result<()>;

    /// The objects whose keys start with `prefix`, in the order of their
    /// keys.
    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>>;
}

/// What holds a store is one: a reference, a box, and a pointer that is
/// counted.
macro_rules! held {
    ($($holder:ty),*) => {$(
        impl<S: Source + ?Sized> Source for $holder {
            fn read(&self, key: &ObjectKey, to: &mut dyn Write) -> Result<bool> {
                (**self).read(key, to)
            }

            fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn Write) -> Result<bool> {
                (**self).read_from(key, offset, to)
            }

            fn read_versioned(
                &self,
                key: &ObjectKey,
                known: Option<&Tag>,
                to: &mut dyn Write,
            ) -> Result<Got> {
                (**self).read_versioned(key, known, to)
            }

            fn size(&self, key: &ObjectKey) -> Result<Size> {
                (**self).size(key)
            }

            fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
                (**self).media_type(key)
            }

            fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
                (**self).metadata(key)
            }
        }

        impl<S: Store + ?Sized> Store for $holder {
            fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
                (**self).write(key, from, meta)
            }

            fn write_if(
                &self,
                key: &ObjectKey,
                from: &Path,
                when: &When,
                meta: &Meta,
            ) -> Result<Wrote> {
                (**self).write_if(key, from, when, meta)
            }

            fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
                (**self).copy(from, to)
            }

            fn delete(&self, key: &ObjectKey) -> Result<()> {
                (**self).delete(key)
            }

            fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
                (**self).list(prefix)
            }
        }
    )*};
}

held!(&S, Box<S>, std::rc::Rc<S>, std::sync::Arc<S>);

/// What the names that a directory keeps for itself begin with. No object
/// is under such a name in a directory.
const KEPT: &str = ".ostore-";
/// The name of the file a directory's writers lock. It is the name it has
/// always been, so that every writer of a directory locks the same file,
/// whichever version of this it is, and none writes over another. It is
/// kept for the directory too, and is never an object.
const LOCK: &str = ".lock";
/// What the name of the file an object is written to before it takes its
/// name begins with.
const STAGED: &str = ".ostore-tmp-";

/// Whether `name` is one a directory keeps for itself.
fn kept(name: &str) -> bool {
    name.starts_with(KEPT) || name == LOCK
}

/// Whether a directory can hold an object under `key`: not one that is
/// named as a folder, and not one with a part that the directory keeps for
/// itself.
fn holds(key: &ObjectKey) -> bool {
    !key.is_folder() && !key.split('/').any(kept)
}

/// Whether `error` is that there is nothing under a path: nothing of that
/// name, or a file where the path has a directory. A bucket has no object
/// under such a key, and so a directory has none.
fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// A store in a directory.
///
/// The version of an object that changes is the digest of its contents, and
/// it is written while a lock on its directory is held, so that the
/// condition it is written on holds when it is written. Reading takes no
/// lock: an object is put in place whole, by renaming it.
///
/// **The directory keeps some names for itself:** a file whose name begins
/// `.ostore-` is its own, and so is one named `.lock`, which is the file
/// its writers lock. A key with such a
/// part is one a bucket takes and a directory does not: there is no object
/// under it, none is listed, and writing one is [`Error::Unsupported`].
///
/// **An object that is named as a folder cannot be held:** its name is a
/// directory's here. There is none to read, and writing one is
/// [`Error::Unsupported`].
///
/// **A media type is not kept, nor a `Cache-Control`, nor metadata.** A
/// file has none, and nothing is written beside it to say one:
/// [`Source::metadata`] answers an empty map for every object, and [`Source::media_type`] answers none for every
/// object.
#[derive(Clone, Debug)]
pub struct FsStore {
    root: PathBuf,
}

impl FsStore {
    /// A store in the directory `root`, which need not be there yet.
    pub fn new(root: impl Into<PathBuf>) -> FsStore {
        FsStore { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, key: &ObjectKey) -> PathBuf {
        self.root.join(key.as_str())
    }

    /// What writing an object under `key` is, where a directory cannot
    /// hold one under it.
    fn refuses(&self, key: &ObjectKey) -> Option<Error> {
        let why = match key.is_folder() {
            true => "a directory cannot hold an object that is named as a folder",
            false if !holds(key) => {
                "a directory keeps the names that begin `.ostore-`, and `.lock`, for itself"
            }
            false => return None,
        };
        Some(Error::Unsupported(format!(
            "{}: {why}",
            self.path(key).display()
        )))
    }

    /// The file at `path` that is an object, if there is one: what is a
    /// directory is no object, as a key that others are under is none in a
    /// bucket.
    fn object(path: &Path) -> Result<Option<File>> {
        match File::open(path) {
            // a directory is opened as a file is, where it can be
            Ok(file) => match file.metadata().map_err(io_at(path))?.is_file() {
                true => Ok(Some(file)),
                false => Ok(None),
            },
            Err(error) if gone(&error) => Ok(None),
            // and where it cannot be, that is what is wrong with it
            Err(_) if path.is_dir() => Ok(None),
            Err(error) => Err(io_at(path)(error)),
        }
    }

    /// What writing an object at `path` is, where a directory is there: a
    /// directory cannot hold both `a` and `a/b`, which a bucket can.
    fn in_the_way(path: &Path) -> Option<Error> {
        path.is_dir().then(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!(
                    "{}: is a directory, which holds other objects: a directory cannot hold an \
                     object of that name as well",
                    path.display()
                ),
            ))
        })
    }

    /// The version of the file at `path`, if there is one.
    fn tag(path: &Path) -> Result<Option<Tag>> {
        match FsStore::object(path)? {
            Some(file) => Ok(Some(tag_of(file).map_err(io_at(path))?)),
            None => Ok(None),
        }
    }
}

/// The version of what `file` holds: `sha512:` and the SHA-512 of its bytes
/// as 128 lower case hexadecimal digits.
fn tag_of(mut file: impl Read) -> io::Result<Tag> {
    let mut digest = Sha512::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => digest.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let mut text = String::from("sha512:");
    for byte in digest.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    Ok(Tag(text))
}

impl FsStore {
    /// Put a copy of the file at `from` at `path`, whole or not at all.
    fn place(from: &Path, path: &Path, dir: &Path) -> Result<()> {
        let source = File::open(from).map_err(io_at(from))?;
        FsStore::place_file(source, path, dir)
    }

    /// Put a copy of what `source` holds at `path`, whole or not at all.
    fn place_file(mut source: File, path: &Path, dir: &Path) -> Result<()> {
        // under a name the directory keeps for itself, which is never listed
        let mut staged = tempfile::Builder::new()
            .prefix(STAGED)
            .tempfile_in(dir)
            .map_err(io_at(dir))?;
        io::copy(&mut source, &mut staged).map_err(io_at(path))?;
        staged.as_file().sync_all().map_err(io_at(path))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o644))
                .map_err(io_at(path))?;
        }
        staged
            .persist(path)
            .map_err(|error| io_at(path)(error.error))?;
        Ok(())
    }
}

impl Source for FsStore {
    fn read(&self, key: &ObjectKey, to: &mut dyn Write) -> Result<bool> {
        if !holds(key) {
            return Ok(false);
        }
        let path = self.path(key);
        match FsStore::object(&path)? {
            Some(mut file) => {
                io::copy(&mut file, to).map_err(io_at(&path))?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn Write) -> Result<bool> {
        if !holds(key) {
            return Ok(false);
        }
        let path = self.path(key);
        match FsStore::object(&path)? {
            Some(mut file) => {
                // at the end of a file and past it there is nothing to
                // read, and a file is not asked for what it cannot have
                let size = file.metadata().map_err(io_at(&path))?.len();
                if offset < size {
                    file.seek(SeekFrom::Start(offset)).map_err(io_at(&path))?;
                    io::copy(&mut file, to).map_err(io_at(&path))?;
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn read_versioned(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        to: &mut dyn Write,
    ) -> Result<Got> {
        // a name that is a directory's is no object's
        if !holds(key) {
            return Ok(Got::Missing);
        }
        let path = self.path(key);
        let Some(mut file) = FsStore::object(&path)? else {
            return Ok(Got::Missing);
        };
        // The file that was opened is read twice, whatever is put under its
        // name meanwhile.
        let tag = tag_of(&mut file).map_err(io_at(&path))?;
        if known == Some(&tag) {
            return Ok(Got::Unchanged);
        }
        file.rewind().map_err(io_at(&path))?;
        io::copy(&mut file, to).map_err(io_at(&path))?;
        Ok(Got::Found(Some(tag)))
    }

    fn size(&self, key: &ObjectKey) -> Result<Size> {
        if !holds(key) {
            return Ok(Size::Missing);
        }
        let path = self.path(key);
        match fs::metadata(&path) {
            Ok(found) if found.is_file() => Ok(Size::Known(found.len())),
            Ok(_) => Ok(Size::Missing),
            Err(error) if gone(&error) => Ok(Size::Missing),
            Err(error) => Err(io_at(&path)(error)),
        }
    }

    fn media_type(&self, _key: &ObjectKey) -> Result<Option<String>> {
        // a file has none, and none is kept beside it
        Ok(None)
    }

    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        // nor is anything else that is said of it
        Ok(match self.size(key)? {
            Size::Missing => None,
            _ => Some(BTreeMap::new()),
        })
    }
}

impl Store for FsStore {
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
        // what no store keeps is refused here too, though none of it is kept
        meta.check()?;
        if let Some(refused) = self.refuses(key) {
            return Err(refused);
        }
        let path = self.path(key);
        if let Some(refused) = FsStore::in_the_way(&path) {
            return Err(refused);
        }
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        FsStore::place(from, &path, dir)
    }

    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote> {
        meta.check()?;
        if let Some(refused) = self.refuses(key) {
            return Err(refused);
        }
        let path = self.path(key);
        // whatever the condition, an object is not written where a
        // directory is
        if let Some(refused) = FsStore::in_the_way(&path) {
            return Err(refused);
        }
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(io_at(dir))?;

        // Held until this returns: the lock is what makes the check and the
        // write one step.
        let at = dir.join(LOCK);
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&at)
            .map_err(io_at(&at))?;
        lock.lock().map_err(io_at(&at))?;
        // checked again under the lock: a directory may have been made meanwhile
        if let Some(refused) = FsStore::in_the_way(&path) {
            return Err(refused);
        }
        let holds = match when {
            When::Absent => path.symlink_metadata().is_err(),
            When::Is(tag) => FsStore::tag(&path)?.as_ref() == Some(tag),
        };
        if !holds {
            return Ok(Wrote::Conflict);
        }

        FsStore::place(from, &path, dir)?;
        Ok(Wrote::Written)
    }

    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
        if let Some(refused) = self.refuses(to) {
            return Err(refused);
        }
        if !holds(from) {
            return Ok(false);
        }
        let source = self.path(from);
        match fs::metadata(&source) {
            Ok(found) if found.is_file() => {}
            Ok(_) => return Ok(false),
            Err(error) if gone(&error) => return Ok(false),
            Err(error) => return Err(io_at(&source)(error)),
        }
        if from == to {
            return Ok(true);
        }
        // The file that was opened is what is copied, whatever is put under
        // its name meanwhile: one that has gone by now was not there.
        let Some(file) = FsStore::object(&source)? else {
            return Ok(false);
        };
        let path = self.path(to);
        if let Some(refused) = FsStore::in_the_way(&path) {
            return Err(refused);
        }
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        FsStore::place_file(file, &path, dir)?;
        Ok(true)
    }

    fn delete(&self, key: &ObjectKey) -> Result<()> {
        // there is none to delete, and the directory of that name is not
        // an object
        if !holds(key) {
            return Ok(());
        }
        let path = self.path(key);
        // A file is removed, and a directory never is, empty or not: what
        // is a directory is no object, and there is none to delete.
        if path.is_dir() {
            return Ok(());
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if gone(&error) => Ok(()),
            Err(_) if path.is_dir() => Ok(()),
            Err(error) => Err(io_at(&path)(error)),
        }
    }

    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
        fn walk(dir: &Path, key: &str, found: &mut Vec<Object>) -> Result<()> {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if gone(&error) => return Ok(()),
                Err(error) => return Err(io_at(dir)(error)),
            };
            for entry in entries {
                let entry = entry.map_err(io_at(dir))?;
                let path = entry.path();
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                // what the directory keeps for itself is no object
                if kept(&name) {
                    continue;
                }
                let key = match key.is_empty() {
                    true => name.clone(),
                    false => format!("{key}/{name}"),
                };
                // A file that has gone since it was found is not there:
                // it is passed over, and is no error.
                let kind = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(error) if gone(&error) => continue,
                    Err(error) => return Err(io_at(&path)(error)),
                };
                if kind.is_dir() {
                    walk(&path, &key, found)?;
                } else if kind.is_file() {
                    let about = match entry.metadata() {
                        Ok(about) => about,
                        Err(error) if gone(&error) => continue,
                        Err(error) => return Err(io_at(&path)(error)),
                    };
                    // what is in the directory under a name that is no key
                    // is no object of the store
                    let Ok(key) = ObjectKey::new(key) else {
                        continue;
                    };
                    found.push(Object {
                        key,
                        size: about.len(),
                        modified: about.modified().map_err(io_at(&path))?,
                    });
                }
            }
            Ok(())
        }
        let mut found = Vec::new();
        // only the directory the prefix is in is walked, and not the whole
        // of the store
        let within = prefix.as_str().rsplit_once('/').map_or("", |(dir, _)| dir);
        // nothing is under a name the directory keeps for itself
        if !within.is_empty() && within.split('/').any(kept) {
            return Ok(found);
        }
        walk(&self.root.join(within), within, &mut found)?;
        found.retain(|object| object.key.starts_with(prefix.as_str()));
        found.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(found)
    }
}

/// A store in memory, for tests and for trying things out. An object's
/// version is a count of the writes the store has had. It keeps the media
/// type, the `Cache-Control` and the metadata an object was written with,
/// and answers them as they were given.
#[derive(Debug, Default)]
pub struct MemoryStore {
    objects: Mutex<Objects>,
}

#[derive(Debug, Default)]
struct Objects {
    writes: u64,
    held: BTreeMap<ObjectKey, Held>,
}

/// An object as memory holds it.
#[derive(Clone, Debug)]
struct Held {
    bytes: Vec<u8>,
    /// Which of the store's writes it was.
    version: u64,
    modified: SystemTime,
    media_type: Option<String>,
    cache_control: Option<String>,
    metadata: BTreeMap<String, String>,
}

impl MemoryStore {
    pub fn new() -> MemoryStore {
        MemoryStore::default()
    }

    /// The `Cache-Control` the object under `key` was written with. There
    /// is none where there is no object, and none where it was written with
    /// none.
    pub fn cache_control(&self, key: &ObjectKey) -> Option<String> {
        let objects = self.objects.lock().unwrap();
        objects
            .held
            .get(key)
            .and_then(|object| object.cache_control.clone())
    }

    /// Set when the object under `key` was last written, if there is one.
    pub fn set_modified(&self, key: &ObjectKey, modified: SystemTime) {
        if let Some(object) = self.objects.lock().unwrap().held.get_mut(key) {
            object.modified = modified;
        }
    }
}

impl Source for MemoryStore {
    fn read(&self, key: &ObjectKey, to: &mut dyn Write) -> Result<bool> {
        let objects = self.objects.lock().unwrap();
        match objects.held.get(key) {
            Some(object) => {
                to.write_all(&object.bytes)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn Write) -> Result<bool> {
        let objects = self.objects.lock().unwrap();
        match objects.held.get(key) {
            Some(object) => {
                let rest = usize::try_from(offset)
                    .ok()
                    .and_then(|offset| object.bytes.get(offset..))
                    .unwrap_or_default();
                to.write_all(rest)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn read_versioned(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        to: &mut dyn Write,
    ) -> Result<Got> {
        let objects = self.objects.lock().unwrap();
        let Some(object) = objects.held.get(key) else {
            return Ok(Got::Missing);
        };
        let tag = Tag(object.version.to_string());
        if known == Some(&tag) {
            return Ok(Got::Unchanged);
        }
        to.write_all(&object.bytes)?;
        Ok(Got::Found(Some(tag)))
    }

    fn size(&self, key: &ObjectKey) -> Result<Size> {
        let objects = self.objects.lock().unwrap();
        Ok(match objects.held.get(key) {
            Some(object) => Size::Known(object.bytes.len() as u64),
            None => Size::Missing,
        })
    }

    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
        let objects = self.objects.lock().unwrap();
        Ok(objects
            .held
            .get(key)
            .and_then(|object| object.media_type.clone()))
    }

    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        let objects = self.objects.lock().unwrap();
        Ok(objects.held.get(key).map(|object| object.metadata.clone()))
    }
}

impl MemoryStore {
    fn store(objects: &mut Objects, key: &ObjectKey, bytes: Vec<u8>, meta: Meta) {
        objects.writes += 1;
        let version = objects.writes;
        objects.held.insert(
            key.clone(),
            Held {
                bytes,
                version,
                modified: SystemTime::now(),
                media_type: meta.media(),
                cache_control: meta.cache(),
                metadata: meta.metadata,
            },
        );
    }
}

impl Store for MemoryStore {
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
        meta.check()?;
        let bytes = fs::read(from).map_err(io_at(from))?;
        MemoryStore::store(&mut self.objects.lock().unwrap(), key, bytes, meta.clone());
        Ok(())
    }

    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote> {
        meta.check()?;
        let bytes = fs::read(from).map_err(io_at(from))?;
        let mut objects = self.objects.lock().unwrap();
        let held = objects
            .held
            .get(key)
            .map(|object| object.version.to_string());
        let holds = match when {
            When::Absent => held.is_none(),
            When::Is(tag) => held.as_ref() == Some(&tag.0),
        };
        if !holds {
            return Ok(Wrote::Conflict);
        }
        MemoryStore::store(&mut objects, key, bytes, meta.clone());
        Ok(Wrote::Written)
    }

    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
        let mut objects = self.objects.lock().unwrap();
        let Some(object) = objects.held.get(from).cloned() else {
            return Ok(false);
        };
        if from != to {
            // the copy is a write of the store's, and a version of its own
            let meta = Meta {
                media_type: object.media_type,
                cache_control: object.cache_control,
                metadata: object.metadata,
            };
            MemoryStore::store(&mut objects, to, object.bytes, meta);
        }
        Ok(true)
    }

    fn delete(&self, key: &ObjectKey) -> Result<()> {
        self.objects.lock().unwrap().held.remove(key);
        Ok(())
    }

    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
        let objects = self.objects.lock().unwrap();
        Ok(objects
            .held
            .iter()
            .filter(|(key, _)| key.starts_with(prefix.as_str()))
            .map(|(key, object)| Object {
                key: key.clone(),
                size: object.bytes.len() as u64,
                modified: object.modified,
            })
            .collect())
    }
}
