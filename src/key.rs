//! The keys of a store's objects.
//!
//! A key is checked once, when it is made, and a store is handed keys that
//! are sound: no store checks one again, and each takes the same keys. What
//! a listing is asked for is a prefix, which is not a key and is not taken
//! for one.

use crate::{Error, Result};
use std::{fmt, ops::Deref, str::FromStr};

fn unsound(what: &'static str, text: &str) -> Error {
    Error::InvalidKey(text.to_string(), what)
}

/// Whether `part` may be a part of a key.
fn part(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".."
}

/// The key of an object in a store: a path from the store's root, as parts
/// with `/` between them, none of them empty, `.` or `..`, and with no `\`
/// and no NUL in it.
///
/// A key does not end in `/`, but for one that is made to: an object that
/// is named as a folder, [`ObjectKey::folder`]. A bucket holds such an
/// object as it holds any other, and a directory cannot.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// # Errors
    ///
    /// [`Error::InvalidKey`] for what is not a key.
    pub fn new(text: impl Into<String>) -> Result<ObjectKey> {
        let text = text.into();
        match !text.contains(['\\', '\0']) && text.split('/').all(part) {
            true => Ok(ObjectKey(text)),
            false => Err(unsound("object key", &text)),
        }
    }

    /// The key of an object that is named as a folder: a key, as
    /// [`ObjectKey::new`] takes one, and one `/` after it. `v2/` is one, and
    /// `a/b/`; `/` is not, and `a//` is not.
    ///
    /// It is what answers a request for a path that ends in `/`, where a
    /// bucket is served over HTTPS. It is asked for by this name of its
    /// own, so that a key that ends in `/` is never made by mistake.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidKey`] for what is not a key and one `/`.
    pub fn folder(text: impl Into<String>) -> Result<ObjectKey> {
        let text = text.into();
        let sound = text
            .strip_suffix('/')
            .is_some_and(|key| !key.contains(['\\', '\0']) && key.split('/').all(part));
        match sound {
            true => Ok(ObjectKey(text)),
            false => Err(unsound("key of an object named as a folder", &text)),
        }
    }

    /// Whether it is the key of an object that is named as a folder: one
    /// that ends in `/`.
    pub fn is_folder(&self) -> bool {
        self.0.ends_with('/')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The prefix that is this key: what lists the object alone, and what
    /// else begins as it does. Of an object that is named as a folder, it
    /// is the prefix of what is under that folder, and of the object.
    pub fn as_prefix(&self) -> Prefix {
        Prefix(self.0.clone())
    }
}

impl Deref for ObjectKey {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ObjectKey {
    type Err = Error;

    /// The key that `text` is, as it is written: one that ends in `/` is
    /// the key of an object that is named as a folder, so that what a key
    /// is written as is read back as that key.
    fn from_str(text: &str) -> Result<ObjectKey> {
        match text.ends_with('/') {
            true => ObjectKey::folder(text),
            false => ObjectKey::new(text),
        }
    }
}

impl PartialEq<str> for ObjectKey {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<String> for ObjectKey {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<&str> for ObjectKey {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// What a listing is asked for: how the keys it gives begin. It is every
/// key, the keys under a directory, or the keys that begin as a name does.
/// It is not a key, and no object is read or written by one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Prefix(String);

impl Prefix {
    /// Every key.
    pub fn all() -> Prefix {
        Prefix(String::new())
    }

    /// # Errors
    ///
    /// [`Error::InvalidKey`] for what no key begins with: one
    /// with `\` or NUL in it, or with a part that is empty, `.` or `..`,
    /// but for the last, which may be empty or the beginning of a name.
    pub fn new(text: impl Into<String>) -> Result<Prefix> {
        let text = text.into();
        let mut parts: Vec<&str> = text.split('/').collect();
        let last = parts.pop().unwrap_or_default();
        let sound = !text.contains(['\\', '\0']) && parts.into_iter().all(part) && last != "..";
        match sound {
            true => Ok(Prefix(text)),
            false => Err(unsound("key prefix", &text)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for Prefix {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Prefix {
    type Err = Error;

    fn from_str(text: &str) -> Result<Prefix> {
        Prefix::new(text)
    }
}
