//! The store a URL names.
//!
//! What kind of store it is is said by the URL's scheme, and what has no
//! `://` in it is the path of a directory. A store that is opened here is
//! used with what the machine has for credentials, and read over HTTPS
//! without saying who reads. A store with credentials that are given is made
//! with its own type.

use crate::{Error, FsStore, Result, Source, Store};

/// What is said of a URL: the URL without the user in it, which may be a
/// secret. The user is what is before an `@` in what names the host, and an
/// `@` in the path is part of the path.
pub(crate) fn shown(url: &str) -> String {
    let (scheme, after) = url.split_once("://").unwrap_or(("", url));
    let (authority, path) = match after.find('/') {
        Some(at) => after.split_at(at),
        None => (after, ""),
    };
    match authority.rsplit_once('@') {
        Some((_, host)) if !scheme.is_empty() => format!("{scheme}://{host}{path}"),
        Some((_, host)) => format!("{host}{path}"),
        None => url.to_string(),
    }
}

/// What a URL names.
enum Named<'a> {
    /// A directory, by its path.
    Directory(&'a str),
    /// A store of another kind, by its scheme.
    Scheme(&'a str),
}

fn named(url: &str) -> Result<Named<'_>> {
    let bad = |why: &str| Error::InvalidStore(format!("{:?} {why}", shown(url)));
    let Some((scheme, rest)) = url.split_once("://") else {
        return match url.is_empty() {
            true => Err(bad("is neither a path nor a URL")),
            false => Ok(Named::Directory(url)),
        };
    };
    if scheme != "file" {
        return Ok(Named::Scheme(scheme));
    }
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err(bad(
            "contains user information: credentials cannot be given in a URI",
        ));
    }
    if rest.contains(['?', '#']) {
        return Err(bad("must not contain a query or fragment"));
    }
    if url.chars().any(|c| c.is_control() || c == ' ') {
        return Err(bad("must not contain spaces or control characters"));
    }
    if !matches!(authority, "" | "localhost") {
        return Err(bad("refers to another host: a file URI must be local"));
    }
    if path.is_empty() {
        return Err(bad("has no path"));
    }
    Ok(Named::Directory(path))
}

/// A store of a kind this build was made without.
#[cfg(not(all(feature = "https", feature = "s3", feature = "gcs", feature = "azure")))]
fn lacks(url: &str, kind: &str, feature: &str) -> Error {
    Error::InvalidStore(format!(
        "{} is {kind} address, but this build lacks the `{feature}` feature",
        shown(url)
    ))
}

/// A URL of no kind of store there is.
fn unsupported(url: &str) -> Error {
    Error::InvalidStore(format!(
        "{:?} is not a file, https, s3, gs or az URI",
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
    match named(url)? {
        Named::Directory(path) => Ok(Box::new(FsStore::new(path))),
        Named::Scheme("https" | "http") => Err(Error::InvalidStore(format!(
            "{:?} is read over HTTPS, and is not written: it is opened as a source",
            shown(url)
        ))),
        Named::Scheme(scheme) => bucket(url, scheme),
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
    match named(url)? {
        Named::Directory(path) => Ok(Box::new(FsStore::new(path))),
        #[cfg(feature = "https")]
        Named::Scheme("https" | "http") => Ok(Box::new(crate::HttpSource::new(
            url,
            crate::HttpAuth::None,
        )?)),
        #[cfg(not(feature = "https"))]
        Named::Scheme("https" | "http") => Err(lacks(url, "an HTTPS", "https")),
        // a store that is written is one that is read
        Named::Scheme(scheme) => Ok(bucket(url, scheme)?),
    }
}

/// The bucket `url` names, whose scheme is `scheme`.
fn bucket(url: &str, scheme: &str) -> Result<Box<dyn Store>> {
    match scheme {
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
        _ => Err(unsupported(url)),
    }
}

#[cfg(test)]
mod tests {
    use super::shown;

    #[test]
    fn a_user_in_a_url_is_not_said_back() {
        assert_eq!(shown("s3://KEY:SECRET@bucket/a/b"), "s3://bucket/a/b");
        assert_eq!(shown("s3://bucket/a@b"), "s3://bucket/a@b");
        assert_eq!(shown("SECRET@bucket/a"), "bucket/a");
        assert_eq!(shown("/srv/objects"), "/srv/objects");
    }
}
