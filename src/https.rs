//! A store that is read over HTTPS.
//!
//! This is how what is public is read: a store that is kept in a bucket or
//! a directory, and served by whatever serves it. Nothing is written this
//! way.

use crate::key::ObjectKey;
use crate::location;
use crate::store::{Got, Size, Source, Tag};
use crate::{
    Error, Result,
    error::{not_taken, read_failed},
};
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

/// How many times a reader is sent on for one request, at most.
const SENT_ON_AT_MOST: u32 = 10;

/// Where a request is, as a server sends it on from the URL it was made
/// to: the URL that is asked next, and whether who the reader is is said
/// there.
///
/// - A reader goes where it is sent on with 301, 302, 303, 307 and 308,
///   which say where in `Location`. One of them that does not say where is
///   an error, and no other answer sends a reader on.
/// - It is sent on ten times at most.
/// - From `https` it goes on to `https` alone.
/// - Who the reader is is said where the scheme, the host and the port are
///   those of the URL the request was made to, and nowhere else. A host is
///   the same whatever case it is written in, and a port that is not
///   written is the scheme's own: 443 for `https` and 80 for `http`. Once it
///   is not said it is not said again for that request, though the reader
///   is sent back to where it began: what sent it back is not the store.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Route {
    /// The scheme, the host and the port of the URL the request was made
    /// to.
    place: Place,
    /// The URL that is asked.
    url: String,
    /// Whether who the reader is is said there.
    says_who: bool,
    /// How many times the request has been sent on.
    sent_on: u32,
}

/// A scheme, a host in lower case, and a port.
type Place = (String, String, u16);

/// The parts of `url`: its scheme in lower case, what names its host as it
/// is written, and what follows that. A URL that is not `http` or `https`,
/// that names no host, or that has a user in it is none a reader is sent to.
fn parts(url: &str) -> std::result::Result<(String, &str, &str), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("{url:?} is not a URL"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(format!("{url:?} is not an http or https URL"));
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    if authority.is_empty() {
        return Err(format!("{url:?} has no host"));
    }
    if authority.contains('@') {
        return Err("a URL with user information in it".to_string());
    }
    Ok((scheme, authority, after))
}

/// The place `url` is at.
fn place(url: &str) -> std::result::Result<Place, String> {
    let (scheme, authority, _) = parts(url)?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (host, port) = v6
                .split_once(']')
                .ok_or_else(|| format!("{url:?} has no host"))?;
            (format!("[{host}]"), port.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), Some(port)),
            None => (authority.to_string(), None),
        },
    };
    let port = match port.filter(|port| !port.is_empty()) {
        Some(port) => port
            .parse()
            .map_err(|_| format!("{url:?} has a port that is not one"))?,
        None if scheme == "https" => 443,
        None => 80,
    };
    if host.is_empty() {
        return Err(format!("{url:?} has no host"));
    }
    Ok((scheme, host.to_ascii_lowercase(), port))
}

/// `path` without its `.` and `..` parts, as a URL's path is read.
fn without_dots(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let parts: Vec<&str> = path.split('/').collect();
    for (at, part) in parts.iter().enumerate() {
        let last = at + 1 == parts.len();
        match *part {
            "." if last => kept.push(""),
            "." => {}
            ".." => {
                // the first part is what is before the first `/`: nothing
                if kept.len() > 1 {
                    kept.pop();
                }
                if last {
                    kept.push("");
                }
            }
            part => kept.push(part),
        }
    }
    kept.join("/")
}

impl Route {
    /// A request to `url`.
    fn from(url: &str) -> std::result::Result<Route, String> {
        Ok(Route {
            place: place(url)?,
            url: url.to_string(),
            says_who: true,
            sent_on: 0,
        })
    }

    /// Whether an answer of `status` sends a reader on.
    fn sends_on(status: u16) -> bool {
        matches!(status, 301 | 302 | 303 | 307 | 308)
    }

    /// The request was answered with `status`, which sends it on, and
    /// `location`, which says where.
    fn sent_on(&mut self, status: u16, location: Option<&str>) -> std::result::Result<(), String> {
        let location = location
            .map(str::trim)
            .filter(|location| !location.is_empty());
        let Some(location) = location else {
            return Err(format!(
                "the server answered {status} and did not say where to"
            ));
        };
        if self.sent_on == SENT_ON_AT_MOST {
            return Err(format!(
                "the reader was sent on more than {SENT_ON_AT_MOST} times"
            ));
        }
        // what follows a `#` names a part of what is answered, and is not
        // asked for
        let location = location.split('#').next().unwrap_or_default();
        let (scheme, authority, after) = parts(&self.url)?;
        let has_scheme = location.split_once(':').is_some_and(|(scheme, _)| {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
        let next = if has_scheme {
            // a whole URL
            location.to_string()
        } else if location.starts_with("//") {
            // a host and a path, with the scheme there is
            format!("{scheme}:{location}")
        } else {
            // a path at the same host: from its root, or from where the
            // path that was asked is
            let (path, _) = after.split_once('?').unwrap_or((after, ""));
            let (to, query) = match location.split_once('?') {
                Some((to, query)) => (to, format!("?{query}")),
                None => (location, String::new()),
            };
            let joined = match to {
                "" => path.to_string(),
                to if to.starts_with('/') => to.to_string(),
                to => format!("{}/{to}", path.rsplit_once('/').map_or("", |(dir, _)| dir)),
            };
            format!("{scheme}://{authority}{}{query}", without_dots(&joined))
        };
        let to = place(&next).map_err(|why| format!("the server sent the reader on to {why}"))?;
        if self.place.0 == "https" && to.0 != "https" {
            return Err("the server sent the reader on from https to http".to_string());
        }
        // once who the reader is is not said, it is not said again
        self.says_who = self.says_who && to == self.place;
        self.url = next;
        self.sent_on += 1;
        Ok(())
    }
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
        let (root, verified) = location::https(url)?;
        // The machine's certificates are read only where a server is to be
        // verified against them: a server of this machine's own, over http,
        // is not, and reading them asks the system, which on a Mac is the
        // keychain and can be slow to answer.
        let tls = match verified {
            true => TlsConfig::builder().root_certs(roots()).build(),
            false => TlsConfig::builder().build(),
        };
        let agent = Agent::config_builder()
            // a status is looked at here, and is not an error of the client's
            .http_status_as_error(false)
            // from https, a server is followed to https alone
            .https_only(verified)
            // Where a server sends a reader on is followed here, and not by
            // the client: which answers are followed, how many times, and
            // where who the reader is is said again, are this store's to
            // say. See [`Route`].
            .max_redirects(0)
            .max_redirects_will_error(false)
            .tls_config(tls)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .user_agent(concat!("ostore/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Ok(HttpSource { root, auth, agent })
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
        // A tag that a server could not have given is none the object is,
        // and it is read: a server reads `*` as any object at all.
        let known = known.filter(|tag| tag.is_entity_tag());
        let mut route = Route::from(&url).map_err(failed)?;
        let response = loop {
            let mut request = match head {
                true => self.agent.head(&route.url),
                false => self.agent.get(&route.url),
            };
            // who the reader is is said at the store's own place alone
            if let Some(auth) = self.auth.header().filter(|_| route.says_who) {
                request = request.header(header::AUTHORIZATION, auth);
            }
            if let Some(tag) = known {
                request = request.header(header::IF_NONE_MATCH, &tag.0);
            }
            if let Some(offset) = from {
                request = request.header(header::RANGE, format!("bytes={offset}-"));
            }
            let response = request.call().map_err(|error| failed(error.to_string()))?;
            if !Route::sends_on(response.status().as_u16()) {
                break response;
            }
            let location = response.headers().get(header::LOCATION);
            let location = location.and_then(|location| location.to_str().ok());
            route
                .sent_on(response.status().as_u16(), location)
                .map_err(failed)?;
        };
        // That an object has not changed is an answer to the version that
        // was said, and to a reader that said none it is no answer.
        if response.status() == StatusCode::NOT_MODIFIED && known.is_none() {
            return Err(failed(
                "the server answered 304 Not Modified, and was not told which version is known"
                    .to_string(),
            ));
        }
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

    /// Write what `response` holds of the object at `at` to `to`, but for
    /// its first `skip` bytes. A read that stops part of the way says what
    /// it was reading, and how much of it had been written.
    fn copy(
        at: &str,
        response: Response<ureq::Body>,
        skip: u64,
        to: &mut dyn io::Write,
    ) -> Result<()> {
        // an object is as large as it is: nothing here says how large
        let mut body = response
            .into_body()
            .into_with_config()
            .limit(u64::MAX)
            .reader();
        if skip > 0 {
            io::copy(&mut io::Read::take(&mut body, skip), &mut io::sink())
                .map_err(|error| read_failed(at, 0, &error))?;
        }
        let mut written = 0u64;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = match io::Read::read(&mut body, &mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(read_failed(at, written, &error)),
            };
            to.write_all(&buffer[..read])
                .map_err(|error| not_taken(at, written, error))?;
            written += read as u64;
        }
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
            Some(response) => HttpSource::copy(&self.url(key), response, 0, to).map(|()| true),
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
                    HttpSource::copy(&self.url(key), response, 0, to).map(|()| true)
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
            _ => HttpSource::copy(&self.url(key), response, offset, to).map(|()| true),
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
            .map(|tag| Tag(tag.trim().to_string()))
            // what is not written as an entity tag is tells no version from
            // the next, and is none
            .filter(Tag::is_entity_tag);
        HttpSource::copy(&self.url(key), response, 0, to)?;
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
    /// name that more than one header gives is given once: with the value
    /// of the first above that has it, and among headers that begin the
    /// same, of the one whose name is first as bytes. Of a header that is
    /// sent twice, the first value is taken. A value that is not printable
    /// ASCII is passed over, and the spaces around one are left off. What serves a bucket may leave these
    /// headers out, and then there is none.
    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        Ok(self.ask(true, key, None, None)?.map(|response| {
            let mut kept = BTreeMap::new();
            for begins in ["x-amz-meta-", "x-goog-meta-", "x-ms-meta-"] {
                // The headers are taken in the order of their names, and not
                // in the order they were sent in, which not every client
                // of HTTP keeps: so the one that wins is the same everywhere.
                let mut headers: Vec<&str> = response
                    .headers()
                    .keys()
                    .map(|name| name.as_str())
                    .filter(|name| name.starts_with(begins))
                    .collect();
                headers.sort_unstable();
                for header in headers {
                    let name = match begins {
                        "x-ms-meta-" => header[begins.len()..].replace('_', "-"),
                        _ => header[begins.len()..].to_string(),
                    };
                    // of a header that is sent twice, the first is taken
                    let value = response.headers().get(header);
                    // a value that is not text is passed over
                    let Some(Ok(value)) = value.map(|value| value.to_str()) else {
                        continue;
                    };
                    if !name.is_empty() {
                        let value = value.trim_matches([' ', '\t']).to_string();
                        kept.entry(name).or_insert(value);
                    }
                }
            }
            kept
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::Route;
    use std::path::PathBuf;

    /// A case: the URL a request is made to, and what each server answers
    /// in turn to send it on. What is expected is each URL that is asked,
    /// with whether who the reader is is said there, or the code of the
    /// error.
    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Case {
        name: String,
        url: String,
        sent_on: Vec<Answer>,
        expect: Expect,
    }

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Answer {
        status: u16,
        /// What the answer's `Location` is, if it has one.
        location: Option<String>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Expect {
        result: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requests: Vec<Request>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Request {
        url: String,
        /// Whether the request says who the reader is.
        credentials: bool,
    }

    /// The cases, with what is expected of each written out by hand.
    fn cases() -> Vec<Case> {
        let answers = |sent_on: &[(u16, Option<&str>)]| -> Vec<Answer> {
            sent_on
                .iter()
                .map(|(status, location)| Answer {
                    status: *status,
                    location: location.map(str::to_string),
                })
                .collect()
        };
        let ok = |name: &str, sent_on: &[(u16, Option<&str>)], requests: &[(&str, bool)]| Case {
            name: name.to_string(),
            url: requests[0].0.to_string(),
            sent_on: answers(sent_on),
            expect: Expect {
                result: "ok".to_string(),
                requests: requests
                    .iter()
                    .map(|(url, credentials)| Request {
                        url: url.to_string(),
                        credentials: *credentials,
                    })
                    .collect(),
            },
        };
        let bad = |name: &str, url: &str, sent_on: &[(u16, Option<&str>)]| Case {
            name: name.to_string(),
            url: url.to_string(),
            sent_on: answers(sent_on),
            expect: Expect {
                result: "io".to_string(),
                requests: Vec::new(),
            },
        };
        let hub = "https://hub.example/objects/v2";
        let eleven: Vec<(u16, Option<&str>)> = vec![(302, Some("/again")); 11];
        let ten: Vec<(u16, Option<&str>)> = vec![(302, Some("/again")); 10];
        let mut ten_requests = vec![(hub, true)];
        ten_requests.extend(vec![("https://hub.example/again", true); 10]);
        vec![
            ok("not-sent-on", &[], &[(hub, true)]),
            // the same scheme, host and port: who reads is said again
            ok(
                "a-path",
                &[(301, Some("/objects/v2/"))],
                &[(hub, true), ("https://hub.example/objects/v2/", true)],
            ),
            ok(
                "a-path-beside",
                &[(302, Some("v3/index.json"))],
                &[
                    (hub, true),
                    ("https://hub.example/objects/v3/index.json", true),
                ],
            ),
            ok(
                "a-path-above",
                &[(302, Some("../blobs/./a"))],
                &[(hub, true), ("https://hub.example/blobs/a", true)],
            ),
            ok(
                "a-query",
                &[(307, Some("/objects/v2?part=1"))],
                &[(hub, true), ("https://hub.example/objects/v2?part=1", true)],
            ),
            ok(
                "a-whole-url",
                &[(308, Some("https://hub.example/blobs/a"))],
                &[(hub, true), ("https://hub.example/blobs/a", true)],
            ),
            ok(
                "a-host-and-a-path",
                &[(303, Some("//hub.example/blobs/a"))],
                &[(hub, true), ("https://hub.example/blobs/a", true)],
            ),
            ok(
                "a-host-in-another-case",
                &[(302, Some("https://Hub.Example/blobs/a"))],
                &[(hub, true), ("https://Hub.Example/blobs/a", true)],
            ),
            ok(
                "a-scheme-in-another-case",
                &[(302, Some("HTTPS://hub.example/blobs/a"))],
                &[(hub, true), ("HTTPS://hub.example/blobs/a", true)],
            ),
            ok(
                "the-port-that-is-the-schemes-own",
                &[(302, Some("https://hub.example:443/blobs/a"))],
                &[(hub, true), ("https://hub.example:443/blobs/a", true)],
            ),
            ok(
                "from-the-port-that-is-the-schemes-own",
                &[(302, Some("http://localhost/blobs/a"))],
                &[
                    ("http://localhost:80/objects/v2", true),
                    ("http://localhost/blobs/a", true),
                ],
            ),
            ok(
                "what-follows-a-hash-is-not-asked-for",
                &[(302, Some("/blobs/a#part"))],
                &[(hub, true), ("https://hub.example/blobs/a", true)],
            ),
            ok(
                "many-times-at-the-same-place",
                &[(301, Some("/a")), (302, Some("/b")), (307, Some("/c"))],
                &[
                    (hub, true),
                    ("https://hub.example/a", true),
                    ("https://hub.example/b", true),
                    ("https://hub.example/c", true),
                ],
            ),
            ok("ten-times", &ten, &ten_requests),
            // another host, another port, another scheme: it is not said
            ok(
                "another-host",
                &[(302, Some("https://cdn.example/blobs/a"))],
                &[(hub, true), ("https://cdn.example/blobs/a", false)],
            ),
            ok(
                "a-host-under-the-same-name",
                &[(302, Some("https://blobs.hub.example/a"))],
                &[(hub, true), ("https://blobs.hub.example/a", false)],
            ),
            ok(
                "a-host-the-name-is-under",
                &[(302, Some("https://example/a"))],
                &[(hub, true), ("https://example/a", false)],
            ),
            ok(
                "another-port",
                &[(302, Some("https://hub.example:8443/blobs/a"))],
                &[(hub, true), ("https://hub.example:8443/blobs/a", false)],
            ),
            ok(
                "another-scheme",
                &[(302, Some("https://localhost:8080/blobs/a"))],
                &[
                    ("http://localhost:8080/objects/v2", true),
                    ("https://localhost:8080/blobs/a", false),
                ],
            ),
            ok(
                "another-scheme-and-its-own-port",
                &[(302, Some("https://localhost/blobs/a"))],
                &[
                    ("http://localhost/objects/v2", true),
                    ("https://localhost/blobs/a", false),
                ],
            ),
            ok(
                "another-name-for-this-machine",
                &[(302, Some("http://127.0.0.1:8080/blobs/a"))],
                &[
                    ("http://localhost:8080/objects/v2", true),
                    ("http://127.0.0.1:8080/blobs/a", false),
                ],
            ),
            // once it is not said, it is not said again for that request
            ok(
                "away-and-back",
                &[
                    (302, Some("https://cdn.example/blobs/a")),
                    (302, Some("https://hub.example/blobs/a")),
                ],
                &[
                    (hub, true),
                    ("https://cdn.example/blobs/a", false),
                    ("https://hub.example/blobs/a", false),
                ],
            ),
            ok(
                "away-and-on-by-a-path",
                &[(302, Some("https://cdn.example/blobs/a")), (302, Some("b"))],
                &[
                    (hub, true),
                    ("https://cdn.example/blobs/a", false),
                    ("https://cdn.example/blobs/b", false),
                ],
            ),
            // what does not send a reader on, and where it is not sent
            bad("eleven-times", hub, &eleven),
            bad("not-told-where", hub, &[(302, None)]),
            bad("told-nowhere", hub, &[(302, Some(""))]),
            bad(
                "from-https-to-http",
                hub,
                &[(302, Some("http://hub.example/blobs/a"))],
            ),
            bad(
                "to-another-kind-of-url",
                hub,
                &[(302, Some("ftp://hub.example/blobs/a"))],
            ),
            bad(
                "to-what-is-no-place",
                hub,
                &[(302, Some("mailto:hub@hub.example"))],
            ),
            bad(
                "to-a-url-with-a-user",
                hub,
                &[(302, Some("https://user:secret@hub.example/a"))],
            ),
            bad("to-no-host", hub, &[(302, Some("https:///blobs/a"))]),
            bad("300-is-not-followed", hub, &[(300, Some("/blobs/a"))]),
            bad("305-is-not-followed", hub, &[(305, Some("/blobs/a"))]),
            bad("306-is-not-followed", hub, &[(306, Some("/blobs/a"))]),
            bad("300-with-nowhere", hub, &[(300, None)]),
        ]
    }

    /// What a case comes to: the requests that are made, or that one of the
    /// answers is an error.
    fn route(case: &Case) -> Expect {
        let io = || Expect {
            result: "io".to_string(),
            requests: Vec::new(),
        };
        let Ok(mut route) = Route::from(&case.url) else {
            return io();
        };
        let asked = |route: &Route| Request {
            url: route.url.clone(),
            credentials: route.says_who,
        };
        let mut requests = vec![asked(&route)];
        for answer in &case.sent_on {
            // an answer that begins with a 3, is not 304, and does not send
            // a reader on is an error, as any answer that is not known is
            if !Route::sends_on(answer.status) {
                assert!((300..400).contains(&answer.status) && answer.status != 304);
                return io();
            }
            if route
                .sent_on(answer.status, answer.location.as_deref())
                .is_err()
            {
                return io();
            }
            requests.push(asked(&route));
        }
        Expect {
            result: "ok".to_string(),
            requests,
        }
    }

    fn run(cases: &[Case]) {
        let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), cases.len(), "two cases have one name");
        for case in cases {
            assert_eq!(route(case), case.expect, "{}", case.name);
        }
    }

    fn path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/redirects.json")
    }

    fn written(cases: &[Case]) -> String {
        let lines: Vec<String> = cases
            .iter()
            .map(|case| serde_json::to_string(case).unwrap())
            .collect();
        format!("[\n{}\n]\n", lines.join(",\n"))
    }

    #[test]
    fn where_a_reader_is_sent_on_and_where_it_says_who_it_is() {
        run(&cases());
    }

    /// The committed vectors are the ones the cases generate.
    #[test]
    fn vectors_on_disk() {
        let text = std::fs::read_to_string(path()).unwrap_or_else(|error| {
            panic!("{}: {error}; run regenerate_vectors", path().display())
        });
        let on_disk: Vec<Case> = serde_json::from_str(&text).unwrap();
        run(&on_disk);
        assert!(
            on_disk == cases() && text == written(&cases()),
            "{} is not what the cases generate: run regenerate_vectors",
            path().display()
        );
    }

    ///     cargo test --features https --lib -- --ignored regenerate_vectors
    #[test]
    #[ignore = "rewrites the vectors"]
    fn regenerate_vectors() {
        std::fs::create_dir_all(path().parent().unwrap()).unwrap();
        std::fs::write(path(), written(&cases())).unwrap();
    }
}
