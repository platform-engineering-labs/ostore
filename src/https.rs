//! A store that is read over HTTPS.
//!
//! This is how what is public is read: a store that is kept in a bucket or
//! a directory, and served by whatever serves it. Nothing is written this
//! way.

use crate::key::ObjectKey;
use crate::store::{Got, Size, Source, Tag};
use crate::{Error, Result};
use std::{
    collections::BTreeMap,
    fmt, io,
    sync::{Arc, OnceLock},
    time::Duration,
};
use ureq::{
    Agent,
    http::{Response, StatusCode, header},
    tls::{Certificate, RootCerts, TlsConfig},
};

/// Whose word is taken for who a server is: the certificates this machine
/// trusts, which its administrator may have added to and taken from. They
/// are read once.
///
/// A machine with none, such as a bare container, gets the list that comes
/// with this program instead. That is only for a machine with no list of its
/// own: a server that the machine's list does not vouch for is refused, and
/// the other list is not asked.
///
/// `SSL_CERT_FILE` and `SSL_CERT_DIR` say where the machine's list is, if it
/// is not where it usually is.
pub(crate) fn roots() -> RootCerts {
    static MACHINE: OnceLock<Option<Arc<Vec<Certificate<'static>>>>> = OnceLock::new();
    let machine = MACHINE.get_or_init(|| {
        let found = rustls_native_certs::load_native_certs();
        let certs: Vec<Certificate<'static>> = found
            .certs
            .iter()
            .map(|cert| Certificate::from_der(cert.as_ref()).to_owned())
            .collect();
        (!certs.is_empty()).then(|| Arc::new(certs))
    });
    match machine {
        Some(certs) => RootCerts::Specific(certs.clone()),
        None => RootCerts::WebPki,
    }
}

/// What a reader says who it is with.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum HttpAuth {
    /// Nothing.
    #[default]
    None,
    Basic {
        username: String,
        password: String,
    },
    Bearer(String),
}

// A secret is not written out, whoever asks.
impl fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HttpAuth::None => "None",
            HttpAuth::Basic { .. } => "Basic(redacted)",
            HttpAuth::Bearer(_) => "Bearer(redacted)",
        })
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            match i <= chunk.len() {
                true => out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

impl HttpAuth {
    fn header(&self) -> Option<String> {
        match self {
            HttpAuth::None => None,
            HttpAuth::Basic { username, password } => Some(format!(
                "Basic {}",
                base64(format!("{username}:{password}").as_bytes())
            )),
            HttpAuth::Bearer(token) => Some(format!("Bearer {token}")),
        }
    }
}

/// What the object under `key` is asked for as: the key as the path of a
/// URL, after the store's root and a `/`.
///
/// Each part of the key is written as it is but for the bytes that would
/// make the URL ask for something else, which are written as `%` and two
/// upper case hexadecimal digits. The `/` between parts stays.
///
/// - **Written as they are:** the letters `A` to `Z` and `a` to `z`, the
///   digits, and `-` `.` `_` `~` `!` `$` `&` `'` `(` `)` `*` `,` `;` `=` `:`
///   `@`. So `sha256:0a1b` is asked for as it is written.
/// - **Encoded:** every other byte. That is `%`, `?`, `#`, the space and
///   `+`, which what serves a bucket may read as a space; `"` `<` `>` `[`
///   `]` `^` `` ` `` `{` `|` `}`; control characters; and every byte of a
///   character that is not ASCII, as it is in UTF-8.
fn requested(key: &ObjectKey) -> String {
    let mut out = String::with_capacity(key.len());
    for byte in key.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' => out.push(byte as char),
            b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b','
            | b';' | b'=' | b':' | b'@' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// A store at a URL.
#[derive(Clone, Debug)]
pub struct HttpSource {
    /// The store's root, without a `/` at its end.
    root: String,
    auth: HttpAuth,
    agent: Agent,
}

impl HttpSource {
    /// The store whose root is at `url`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidStore`] unless the URL is `https://`, a host and a
    /// path, with no user, query or fragment: a secret is not in a URL, and
    /// a store's objects are under its path. `http://` is taken for this
    /// machine alone, `localhost` and the loopback addresses, where there is
    /// nobody between to listen.
    pub fn new(url: &str, auth: HttpAuth) -> Result<HttpSource> {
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
        // The machine's certificates are read only where a server is to be
        // verified against them: a server of this machine's own, over http,
        // is not, and reading them asks the system, which on a Mac is the
        // keychain and can be slow to answer.
        let tls = match scheme {
            "https" => TlsConfig::builder().root_certs(roots()).build(),
            _ => TlsConfig::builder().build(),
        };
        let agent = Agent::config_builder()
            // a status is looked at here, and is not an error of the client's
            .http_status_as_error(false)
            .https_only(scheme == "https")
            .tls_config(tls)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .user_agent(concat!("ostore/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Ok(HttpSource {
            root: url.trim_end_matches('/').to_string(),
            auth,
            agent,
        })
    }

    fn url(&self, key: &ObjectKey) -> String {
        format!("{}/{}", self.root, requested(key))
    }

    /// Ask for the object under `key`: for what there is of it, with `head`,
    /// or for the object, from the byte `from` to its end if that is said.
    /// `Ok(None)` if there is none.
    fn ask(
        &self,
        head: bool,
        key: &ObjectKey,
        known: Option<&Tag>,
        from: Option<u64>,
    ) -> Result<Option<Response<ureq::Body>>> {
        let url = self.url(key);
        let failed = |why: String| Error::Io(io::Error::other(format!("{url}: {why}")));
        let mut request = match head {
            true => self.agent.head(&url),
            false => self.agent.get(&url),
        };
        if let Some(auth) = self.auth.header() {
            request = request.header(header::AUTHORIZATION, auth);
        }
        if let Some(tag) = known {
            request = request.header(header::IF_NONE_MATCH, &tag.0);
        }
        if let Some(offset) = from {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let response = request.call().map_err(|error| failed(error.to_string()))?;
        match response.status() {
            StatusCode::OK | StatusCode::NOT_MODIFIED => Ok(Some(response)),
            // a part of the object, and an object that ends before where the
            // part was to begin: both are answers to one who asked for a part
            StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if from.is_some() => {
                Ok(Some(response))
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => Ok(None),
            // What serves a bucket says this of an object that is not
            // there, to a reader that may not list it.
            StatusCode::FORBIDDEN if self.auth == HttpAuth::None => Ok(None),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Err(Error::AccessDenied(format!("{url}: {}", response.status())))
            }
            status => Err(failed(status.to_string())),
        }
    }

    /// Write what `response` holds to `to`, but for its first `skip` bytes.
    fn copy(response: Response<ureq::Body>, skip: u64, to: &mut dyn io::Write) -> Result<()> {
        // an object is as large as it is: nothing here says how large
        let mut body = response
            .into_body()
            .into_with_config()
            .limit(u64::MAX)
            .reader();
        if skip > 0 {
            io::copy(&mut io::Read::take(&mut body, skip), &mut io::sink())?;
        }
        io::copy(&mut body, to)?;
        Ok(())
    }

    /// Where the part of an object that `response` holds begins, as its
    /// `Content-Range` says: `bytes 5-9/10`.
    fn begins(response: &Response<ureq::Body>) -> Option<u64> {
        let range = response
            .headers()
            .get(header::CONTENT_RANGE)?
            .to_str()
            .ok()?;
        let (first, _) = range.trim().strip_prefix("bytes")?.trim().split_once('-')?;
        first.trim().parse().ok()
    }
}

impl Source for HttpSource {
    fn read(&self, key: &ObjectKey, to: &mut dyn io::Write) -> Result<bool> {
        match self.ask(false, key, None, None)? {
            Some(response) => HttpSource::copy(response, 0, to).map(|()| true),
            None => Ok(false),
        }
    }

    fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn io::Write) -> Result<bool> {
        if offset == 0 {
            return self.read(key, to);
        }
        let Some(response) = self.ask(false, key, None, Some(offset))? else {
            return Ok(false);
        };
        match response.status() {
            // the object ends before the offset: there is nothing of it to
            // write
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(true),
            StatusCode::PARTIAL_CONTENT => match HttpSource::begins(&response) {
                Some(begins) if begins == offset => {
                    HttpSource::copy(response, 0, to).map(|()| true)
                }
                // a part that is not the one that was asked for is not
                // written as if it were
                _ => Err(Error::Io(io::Error::other(format!(
                    "{}: the server answered with a part of the object that does not begin at \
                     byte {offset}",
                    self.url(key)
                )))),
            },
            // A server that does not give parts of an object gives all of
            // it, and what is before the offset is read and left out.
            _ => HttpSource::copy(response, offset, to).map(|()| true),
        }
    }

    fn read_versioned(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        to: &mut dyn io::Write,
    ) -> Result<Got> {
        let Some(response) = self.ask(false, key, known, None)? else {
            return Ok(Got::Missing);
        };
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(Got::Unchanged);
        }
        // Without a tag there is no telling one version from the next, and
        // the object is fetched each time.
        let tag = response
            .headers()
            .get(header::ETAG)
            .and_then(|tag| tag.to_str().ok())
            .filter(|tag| !tag.is_empty())
            .map(|tag| Tag(tag.to_string()));
        HttpSource::copy(response, 0, to)?;
        Ok(Got::Found(tag))
    }

    fn size(&self, key: &ObjectKey) -> Result<Size> {
        Ok(match self.ask(true, key, None, None)? {
            None => Size::Missing,
            Some(response) => {
                let length = response.headers().get(header::CONTENT_LENGTH);
                match length.and_then(|length| length.to_str().ok()?.parse().ok()) {
                    Some(bytes) => Size::Known(bytes),
                    // it is there, and how big it is is not said
                    None => Size::Unknown,
                }
            }
        })
    }

    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
        // what the server answers as the object's `Content-Type`
        Ok(self.ask(true, key, None, None)?.and_then(|response| {
            let said = response.headers().get(header::CONTENT_TYPE)?;
            let said = said.to_str().ok()?.trim();
            (!said.is_empty()).then(|| said.to_string())
        }))
    }

    /// What the server answers of the object as the headers a bucket
    /// answers its metadata with: `x-amz-meta-<name>`, `x-goog-meta-<name>`
    /// and `x-ms-meta-<name>`, each without what it begins with, since
    /// which kind of bucket is behind a server is not known. A name is in
    /// lower case, as a header's is read. In a name from `x-ms-meta-`, each
    /// `_` is a `-`: that is how a store in Blob Storage writes a `-`. A
    /// name that more than one of them has is given once, with the value of
    /// the first above that has it. What serves a bucket may leave these
    /// headers out, and then there is none.
    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        Ok(self.ask(true, key, None, None)?.map(|response| {
            let mut kept = BTreeMap::new();
            for begins in ["x-amz-meta-", "x-goog-meta-", "x-ms-meta-"] {
                for (name, value) in response.headers() {
                    let Some(name) = name.as_str().strip_prefix(begins) else {
                        continue;
                    };
                    let Ok(value) = value.to_str() else {
                        continue;
                    };
                    let name = match begins {
                        "x-ms-meta-" => name.replace('_', "-"),
                        _ => name.to_string(),
                    };
                    if !name.is_empty() {
                        kept.entry(name).or_insert_with(|| value.trim().to_string());
                    }
                }
            }
            kept
        }))
    }
}
