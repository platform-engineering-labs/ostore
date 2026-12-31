//! The store a URL names.
//!
//! What kind of store it is is said by the URL's scheme, and what has no
//! `://` in it is the path of a directory. A store that is opened here is
//! used with what the machine has for credentials, and read over HTTPS
//! without saying who reads. A store with credentials that are given is made
//! with its own type.

use crate::location::{Location, locate, shown};
use crate::{Error, FsStore, Result, Source, Store};

/// A store of a kind this build was made without.
#[cfg(not(all(feature = "https", feature = "s3", feature = "gcs", feature = "azure")))]
fn lacks(url: &str, kind: &str, feature: &str) -> Error {
    Error::InvalidStore(format!(
        "{} is {kind} address, but this build lacks the `{feature}` feature",
        shown(url)
    ))
}

/// The store `url` names, to read and to write:
///
/// - `s3://bucket/path`: a bucket of S3, with the `s3` feature.
/// - `gs://bucket/path`: a bucket of Google Cloud Storage, with the `gcs`
///   feature.
/// - `az://account/container/path`: a container of Azure Blob Storage, with
///   the `azure` feature.
/// - `file:///path`, with no host or `localhost`: a directory.
/// - Anything with no `://` in it: a directory, by its path.
///
/// A bucket is used with what the machine has for credentials.
///
/// # Errors
///
/// [`Error::InvalidStore`] for a URL of another kind, for `https://`, which
/// is read and not written, for one a store of its kind does not take, and
/// for a kind of store this build was made without: the error names the
/// feature. And what making a store of that kind gives.
pub fn open(url: &str) -> Result<Box<dyn Store>> {
    match locate(url)? {
        Location::Directory { path } => Ok(Box::new(FsStore::new(path))),
        Location::Https { .. } => Err(Error::InvalidStore(format!(
            "{:?} is read over HTTPS, and is not written: it is opened as a source",
            shown(url)
        ))),
        _ => bucket(url),
    }
}

/// The store `url` names, to read: any that [`open`] takes, and
///
/// - `https://host/path`: a server, with the `https` feature. `http://` is
///   taken for `localhost`, `127.0.0.1` and `::1` alone.
///
/// # Errors
///
/// As [`open`], but for `https://`.
pub fn open_source(url: &str) -> Result<Box<dyn Source>> {
    match locate(url)? {
        Location::Directory { path } => Ok(Box::new(FsStore::new(path))),
        #[cfg(feature = "https")]
        Location::Https { .. } => Ok(Box::new(crate::HttpSource::new(
            url,
            crate::HttpAuth::None,
        )?)),
        #[cfg(not(feature = "https"))]
        Location::Https { .. } => Err(lacks(url, "an HTTPS", "https")),
        // a store that is written is one that is read
        _ => Ok(bucket(url)?),
    }
}

/// The bucket `url` names, which is where a store can be.
fn bucket(url: &str) -> Result<Box<dyn Store>> {
    match url.split_once("://").map_or("", |(scheme, _)| scheme) {
        #[cfg(feature = "s3")]
        "s3" => Ok(Box::new(crate::S3Store::new(
            url,
            crate::S3Credentials::Ambient,
        )?)),
        #[cfg(not(feature = "s3"))]
        "s3" => Err(lacks(url, "an S3", "s3")),
        #[cfg(feature = "gcs")]
        "gs" => Ok(Box::new(crate::GcsStore::new(
            url,
            crate::GcsCredentials::Ambient,
        )?)),
        #[cfg(not(feature = "gcs"))]
        "gs" => Err(lacks(url, "a Google Cloud Storage", "gcs")),
        #[cfg(feature = "azure")]
        "az" => Ok(Box::new(crate::AzureStore::new(
            url,
            crate::AzureCredentials::Ambient,
        )?)),
        #[cfg(not(feature = "azure"))]
        "az" => Err(lacks(url, "an Azure Blob Storage", "azure")),
        _ => Err(Error::InvalidStore(format!(
            "{:?} is not a file, https, s3, gs or az URI",
            shown(url)
        ))),
    }
}
