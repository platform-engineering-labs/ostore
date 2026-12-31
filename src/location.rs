//! Where a store is: what a URL names, worked out from its text alone.
//!
//! Nothing is opened and nothing is asked of anything to say where a store
//! is, so that the same text is the same place in every implementation, and
//! in a program that was built without the kind of store it names.

use crate::{Error, Result};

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

/// Where a store is, as its URL says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Location {
    /// A directory, at a path: of `file:///srv/objects`, and of what has no
    /// `://` in it, as it is written.
    Directory { path: String },
    /// A server that is read, at a root: the URL without a `/` at its end.
    Https { root: String },
    /// A bucket of S3, and what every key begins with there: empty, or
    /// parts with a `/` after each.
    S3 { bucket: String, prefix: String },
    /// A bucket of Google Cloud Storage, and what every key begins with.
    Gcs { bucket: String, prefix: String },
    /// A container of Azure Blob Storage, the storage account it is in,
    /// and what every key begins with.
    Azure {
        account: String,
        container: String,
        prefix: String,
    },
}

/// Where the store `url` names is, from the text of the URL alone: nothing
/// is opened, and a kind of store this build was made without is located
/// all the same.
///
/// # Errors
///
/// [`Error::InvalidStore`] for what names no store: see [`crate::open`].
/// A user that is in the URL is not said back.
pub fn locate(url: &str) -> Result<Location> {
    let bad = |why: &str| Error::InvalidStore(format!("{:?} {why}", shown(url)));
    let Some((scheme, rest)) = url.split_once("://") else {
        return match url.is_empty() {
            true => Err(bad("is neither a path nor a URL")),
            false => Ok(Location::Directory {
                path: url.to_string(),
            }),
        };
    };
    match scheme {
        "file" => {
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
            Ok(Location::Directory {
                path: path.to_string(),
            })
        }
        "https" | "http" => https(url).map(|(root, _)| Location::Https { root }),
        "s3" => bucket(url, "s3").map(|(bucket, prefix)| Location::S3 { bucket, prefix }),
        "gs" => bucket(url, "gs").map(|(bucket, prefix)| Location::Gcs { bucket, prefix }),
        "az" => azure(url).map(|(account, container, prefix)| Location::Azure {
            account,
            container,
            prefix,
        }),
        _ => Err(bad("is not a file, https, s3, gs or az URI")),
    }
}

/// The root of `https://host/path`, without a `/` at its end, and whether
/// the server is to be verified: one that is read over `https` is.
pub(crate) fn https(url: &str) -> Result<(String, bool)> {
    // what is said of a URL is said without the user in it, which may be
    // a secret
    let shown = match url.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('/').map_or(rest, |(host, _)| host) {
            host if host.contains('@') => {
                let after = &rest[host.rfind('@').unwrap_or(0) + 1..];
                format!("{scheme}://{after}")
            }
            _ => url.to_string(),
        },
        None => url.to_string(),
    };
    let bad = |why: &str| Error::InvalidStore(format!("{shown:?} {why}"));
    let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("is not a URL"))?;
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(bad("has no host"));
    }
    if authority.contains('@') {
        return Err(bad(
            "contains user information: credentials cannot be given in a URL",
        ));
    }
    if rest.contains(['?', '#']) {
        return Err(bad("must not contain a query or fragment"));
    }
    if url.chars().any(|c| c.is_control() || c == ' ') {
        return Err(bad("must not contain spaces or control characters"));
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    match scheme {
        "https" => {}
        "http" if matches!(host, "localhost" | "127.0.0.1" | "::1") => {}
        "http" => {
            return Err(bad("must use https: http is allowed only for localhost"));
        }
        _ => return Err(bad("is not an https URL")),
    }
    Ok((url.trim_end_matches('/').to_string(), scheme == "https"))
}

/// The bucket of `s3://bucket/path` or `gs://bucket/path`, and what every
/// key begins with there: the parts of the path that are not empty, with a
/// `/` after each.
pub(crate) fn bucket(url: &str, scheme: &str) -> Result<(String, String)> {
    // what is said of a URL is said without the user in it, which may be
    // a secret
    let shown = shown(url);
    let (_, after) = url.split_once("://").unwrap_or(("", url));
    let authority = after
        .split_once('/')
        .map_or(after, |(authority, _)| authority);
    let bad = |why: &str| Error::InvalidStore(format!("{shown:?} {why}"));
    let rest = url
        .strip_prefix(scheme)
        .and_then(|rest| rest.strip_prefix("://"))
        .ok_or_else(|| {
            bad(match scheme {
                "s3" => "is not an s3 URL",
                _ => "is not a gs URL",
            })
        })?;
    if authority.contains('@')
        || rest.contains(['?', '#'])
        || rest.chars().any(|c| c.is_control() || c == ' ')
    {
        return Err(bad(
            "must not contain user information, a query, a fragment, spaces or control \
             characters",
        ));
    }
    let (bucket, path) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket.is_empty() {
        return Err(bad("has no bucket"));
    }
    let prefix = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| format!("{part}/"))
        .collect();
    Ok((bucket.to_string(), prefix))
}

/// The storage account, the container and what every key begins with, of
/// `az://account/container/path`.
pub(crate) fn azure(url: &str) -> Result<(String, String, String)> {
    // what is said of a URL is said without the user in it, which may be a
    // secret
    let shown = shown(url);
    let (_, after) = url.split_once("://").unwrap_or(("", url));
    let authority = after
        .split_once('/')
        .map_or(after, |(authority, _)| authority);
    let bad = |why: &str| Error::InvalidStore(format!("{shown:?} {why}"));
    let rest = url
        .strip_prefix("az://")
        .ok_or_else(|| bad("is not an az URL"))?;
    if authority.contains('@')
        || rest.contains(['?', '#'])
        || rest.chars().any(|c| c.is_control() || c == ' ')
    {
        return Err(bad(
            "must not contain user information, a query, a fragment, spaces or control characters",
        ));
    }
    // The account is where a host is, and nowhere else: what follows an
    // empty one is not taken for it.
    let (account, path) = rest.split_once('/').unwrap_or((rest, ""));
    if account.is_empty() {
        return Err(bad("has no storage account"));
    }
    let mut named = path.split('/').filter(|part| !part.is_empty());
    // An account's name becomes the name of a host, so it is held to what
    // Azure allows one to be.
    if !(3..=24).contains(&account.len())
        || !account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(bad(
            "must begin with the name of a storage account, which is 3 to 24 lower case letters \
             and digits: az://account/container/path",
        ));
    }
    let container = named.next().ok_or_else(|| {
        bad("has no container: an address is az://account/container/path, the storage account first")
    })?;
    let fits = (3..=63).contains(&container.len())
        && container
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !container.starts_with('-')
        && !container.ends_with('-')
        && !container.contains("--");
    if !fits && container != "$web" && container != "$root" {
        return Err(bad(
            "names a container that cannot be: one is 3 to 63 lower case letters, digits and \
             single hyphens",
        ));
    }
    let prefix = named.map(|part| format!("{part}/")).collect();
    Ok((account.to_string(), container.to_string(), prefix))
}

#[cfg(test)]
mod tests {
    use super::{azure, shown};

    #[test]
    fn a_user_in_a_url_is_not_said_back() {
        assert_eq!(shown("s3://KEY:SECRET@bucket/a/b"), "s3://bucket/a/b");
        assert_eq!(shown("s3://bucket/a@b"), "s3://bucket/a@b");
        assert_eq!(shown("SECRET@bucket/a"), "bucket/a");
        assert_eq!(shown("/srv/objects"), "/srv/objects");
    }

    #[test]
    fn an_address_is_an_account_a_container_and_a_path() {
        let (account, container, prefix) = azure("az://pelstore/repos/a/b").unwrap();
        assert_eq!(
            (account.as_str(), container.as_str(), prefix.as_str()),
            ("pelstore", "repos", "a/b/")
        );
        let (_, _, prefix) = azure("az://pelstore/repos").unwrap();
        assert_eq!(prefix, "");
    }

    #[test]
    fn an_account_that_could_not_name_a_host_is_refused() {
        for url in [
            "az://",
            "az://pelstore",
            "az://Pel.Store/repos",
            "az://evil.example/repos",
            "az://ab/repos",
            "az://pelstore/Re_pos",
            "az://pelstore/-repos",
            "az://key@pelstore/repos",
            "az://pelstore/repos?sig=1",
            "gs://pelstore/repos",
        ] {
            assert!(azure(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_secret_in_an_address_is_not_said_back() {
        let error = azure("az://hunter2@Bad/repos").unwrap_err().to_string();
        assert!(!error.contains("hunter2"), "{error}");
    }
}
