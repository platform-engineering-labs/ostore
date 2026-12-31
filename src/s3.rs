//! A store in an S3 bucket.
//!
//! Nothing about the bucket is configured: its region is asked of S3 each
//! time, and there is no endpoint to set, so this is for AWS's S3 and not
//! for other stores that speak its protocol.
//!
//! The client is AWS's own, which is asynchronous. It is driven from here on
//! a runtime of this store's, so that what uses a store need not be.
//!
//! **A store is not to be called on a thread that is running asynchronous
//! tasks:** tokio panics where one runtime is driven from inside another. A
//! program that is asynchronous calls it from a thread for what blocks:
//! tokio's `spawn_blocking`.

use crate::key::{ObjectKey, Prefix};
use crate::store::{Got, Meta, Object, Size, Source, Store, Tag, When, Wrote};
use crate::{Error, Result, error::io_at, open::shown};
use aws_credential_types::provider::error::CredentialsError;
use aws_sdk_s3::{
    Client,
    config::{Credentials, ProvideCredentials, Region},
    error::SdkError,
    operation::head_object::HeadObjectOutput,
    primitives::{ByteStream, Length},
    types::{CompletedMultipartUpload, CompletedPart},
};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::{self, Write},
    path::Path,
    time::{Duration, SystemTime},
};
use tokio::runtime::Runtime;

/// What a store in S3 is used with.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum S3Credentials {
    /// What the machine has: the environment, a profile, SSO or a role.
    /// With none at all, a store is read as anybody may read it, and is not
    /// written.
    #[default]
    Ambient,
    /// A profile of AWS's configuration, by name.
    Profile(String),
    Keys {
        access_key_id: String,
        secret_access_key: String,
        session_token: Option<String>,
    },
}

// A secret is not written out, whoever asks.
impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            S3Credentials::Ambient => f.write_str("Ambient"),
            S3Credentials::Profile(name) => write!(f, "Profile({name:?})"),
            S3Credentials::Keys { .. } => f.write_str("Keys(redacted)"),
        }
    }
}

/// An object larger than this is written in parts.
const MULTIPART_OVER: u64 = 64 << 20;
/// The size of a part.
const PART: u64 = 32 << 20;
/// An object larger than this is copied in parts: S3 copies no more than
/// 5 GiB in one request.
const COPY_PARTS_OVER: u64 = 5 << 30;
/// The size of a part of a copy.
const COPY_PART: u64 = 1 << 30;

/// A store in a bucket.
pub struct S3Store {
    runtime: Runtime,
    client: Client,
    bucket: String,
    /// What every key begins with: empty, or parts with a `/` after each.
    prefix: String,
    /// Whether nothing says who is asking.
    anonymous: bool,
}

impl fmt::Debug for S3Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "S3Store(s3://{}/{})", self.bucket, self.prefix)
    }
}

/// The status a failed request was answered with, if it was answered.
fn status<E>(error: &SdkError<E>) -> Option<u16> {
    error
        .raw_response()
        .map(|response| response.status().as_u16())
}

impl S3Store {
    /// The store whose root is at `url`: `s3://bucket/path`.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidStore`] unless the URL is `s3://`, a bucket
    ///   and a path, with no user, query or fragment, and if there is no
    ///   such bucket.
    /// - [`Error::AccessDenied`] if the machine has credentials that cannot
    ///   be used: ones that have run out are not taken for none.
    pub fn new(url: &str, credentials: S3Credentials) -> Result<S3Store> {
        // what is said of a URL is said without the user in it, which may be
        // a secret
        let shown = shown(url);
        let (_, after) = url.split_once("://").unwrap_or(("", url));
        let authority = after
            .split_once('/')
            .map_or(after, |(authority, _)| authority);
        let bad = |why: &str| Error::InvalidStore(format!("{shown:?} {why}"));
        let rest = url
            .strip_prefix("s3://")
            .ok_or_else(|| bad("is not an s3 URL"))?;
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
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let prefix = parts.iter().map(|part| format!("{part}/")).collect();

        let region = region_of(bucket).map_err(|why| bad(&why))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let loader = || {
            let loader = aws_config::from_env().region(Region::new(region.clone()));
            match &credentials {
                S3Credentials::Ambient => loader,
                S3Credentials::Profile(name) => loader.profile_name(name),
                S3Credentials::Keys {
                    access_key_id,
                    secret_access_key,
                    session_token,
                } => loader.credentials_provider(Credentials::new(
                    access_key_id,
                    secret_access_key,
                    session_token.clone(),
                    None,
                    "ostore",
                )),
            }
        };
        let mut config = runtime.block_on(loader().load());
        // Credentials are asked for now, so that having none is known, and
        // having ones that cannot be used is said and not taken for none.
        let found = match config.credentials_provider() {
            Some(provider) => runtime.block_on(provider.provide_credentials()),
            None => Err(CredentialsError::not_loaded(
                "no credentials are configured",
            )),
        };
        let anonymous = match found {
            Ok(_) => false,
            Err(CredentialsError::CredentialsNotLoaded(_))
                if credentials == S3Credentials::Ambient =>
            {
                config = runtime.block_on(loader().no_credentials().load());
                true
            }
            Err(error) => return Err(Error::AccessDenied(format!("{url}: {error}"))),
        };
        Ok(S3Store {
            client: Client::new(&config),
            runtime,
            bucket: bucket.to_string(),
            prefix,
            anonymous,
        })
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    /// What a request that failed is, where `Ok(None)` is an object that is
    /// not there.
    fn failed<E: std::error::Error + 'static>(
        &self,
        key: &str,
        error: SdkError<E>,
    ) -> Result<Option<()>> {
        let at = format!("s3://{}/{}", self.bucket, self.key(key));
        match status(&error) {
            Some(404) => Ok(None),
            // S3 says this of an object that is not there, to one who may
            // not list the bucket.
            Some(403) if self.anonymous => Ok(None),
            Some(401 | 403) => Err(Error::AccessDenied(at)),
            _ => {
                let why = aws_sdk_s3::error::DisplayErrorContext(&error);
                Err(Error::Io(io::Error::other(format!("{at}: {why}"))))
            }
        }
    }

    fn writable(&self) -> Result<()> {
        match self.anonymous {
            true => Err(Error::NoCredentials(format!(
                "s3://{}: no credentials available for writing",
                self.bucket
            ))),
            false => Ok(()),
        }
    }

    /// Write a file in parts, each read from the file as it is sent.
    async fn write_parts(
        &self,
        key: &ObjectKey,
        from: &Path,
        size: u64,
        meta: &Meta,
    ) -> Result<()> {
        let object = self.key(key);
        let failed = |why: String| {
            Error::Io(io::Error::other(format!(
                "s3://{}/{object}: {why}",
                self.bucket
            )))
        };
        let started = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(&object)
            .set_cache_control(meta.cache_control.clone())
            .set_content_type(meta.media_type.clone())
            .set_metadata(said(meta))
            .send()
            .await
            .map_err(|error| failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string()))?;
        let upload = started.upload_id().unwrap_or_default().to_string();
        let sent = async {
            let mut parts = Vec::new();
            let mut offset = 0;
            while offset < size {
                let length = PART.min(size - offset);
                let body = ByteStream::read_from()
                    .path(from)
                    .offset(offset)
                    .length(Length::Exact(length))
                    .build()
                    .await
                    .map_err(|error| failed(error.to_string()))?;
                let number = parts.len() as i32 + 1;
                let part = self
                    .client
                    .upload_part()
                    .bucket(&self.bucket)
                    .key(&object)
                    .upload_id(&upload)
                    .part_number(number)
                    .body(body)
                    .send()
                    .await
                    .map_err(|error| {
                        failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
                    })?;
                parts.push(
                    CompletedPart::builder()
                        .part_number(number)
                        .set_e_tag(part.e_tag().map(str::to_string))
                        .build(),
                );
                offset += length;
            }
            self.client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(&object)
                .upload_id(&upload)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await
                .map_err(|error| {
                    failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
                })?;
            Ok(())
        };
        let done: Result<()> = sent.await;
        if done.is_err() {
            // what was sent of it is not left to be paid for
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&self.bucket)
                .key(&object)
                .upload_id(&upload)
                .send()
                .await;
        }
        done
    }
}

impl S3Store {
    /// What names the object under `key` as what a copy is made of.
    fn copy_source(&self, key: &ObjectKey) -> String {
        encoded(&format!("{}/{}", self.bucket, self.key(key)))
    }

    /// Copy the object under `from`, of which `found` is what there is, to
    /// `to` in parts of `part` bytes, each copied by S3. An object that is
    /// copied in parts is a new one, and takes nothing from the one it is a
    /// copy of: its media type and its `Cache-Control` are said again.
    async fn copy_parts(
        &self,
        from: &ObjectKey,
        to: &ObjectKey,
        found: &HeadObjectOutput,
        part: u64,
    ) -> Result<()> {
        let object = self.key(to);
        let size = found
            .content_length()
            .and_then(|size| u64::try_from(size).ok())
            .unwrap_or(0);
        let failed = |why: String| {
            Error::Io(io::Error::other(format!(
                "s3://{}/{object}: {why}",
                self.bucket
            )))
        };
        let started = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(&object)
            .set_metadata(found.metadata().cloned())
            .set_cache_control(found.cache_control().map(str::to_string))
            .set_content_type(found.content_type().map(str::to_string))
            .send()
            .await
            .map_err(|error| failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string()))?;
        let upload = started.upload_id().unwrap_or_default().to_string();
        let sent = async {
            let mut parts = Vec::new();
            let mut offset = 0;
            while offset < size {
                let length = part.min(size - offset);
                let number = parts.len() as i32 + 1;
                let copied = self
                    .client
                    .upload_part_copy()
                    .bucket(&self.bucket)
                    .key(&object)
                    .upload_id(&upload)
                    .part_number(number)
                    .copy_source(self.copy_source(from))
                    .copy_source_range(format!("bytes={offset}-{}", offset + length - 1))
                    // every part is of the object that was found, and not of
                    // one that was written under its key meanwhile
                    .set_copy_source_if_match(found.e_tag().map(str::to_string))
                    .send()
                    .await
                    .map_err(|error| {
                        failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
                    })?;
                parts.push(
                    CompletedPart::builder()
                        .part_number(number)
                        .set_e_tag(
                            copied
                                .copy_part_result()
                                .and_then(|result| result.e_tag())
                                .map(str::to_string),
                        )
                        .build(),
                );
                offset += length;
            }
            self.client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(&object)
                .upload_id(&upload)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await
                .map_err(|error| {
                    failed(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
                })?;
            Ok(())
        };
        let done: Result<()> = sent.await;
        if done.is_err() {
            // what was copied of it is not left to be paid for
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&self.bucket)
                .key(&object)
                .upload_id(&upload)
                .send()
                .await;
        }
        done
    }

    /// Ask for the object under `key`, from the byte `from` to its end if
    /// that is said, and write it to `to`. With `known`, an object that is
    /// that version is not read.
    async fn get(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        from: Option<u64>,
        to: &mut dyn Write,
    ) -> Result<Got> {
        let mut request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(self.key(key));
        if let Some(tag) = known {
            request = request.if_none_match(&tag.0);
        }
        if let Some(offset) = from {
            request = request.range(format!("bytes={offset}-"));
        }
        let mut found = match request.send().await {
            Ok(found) => found,
            Err(error) if status(&error) == Some(304) => return Ok(Got::Unchanged),
            // The object ends before where the part was to begin: it is
            // there, and there is nothing of it to write.
            Err(error) if from.is_some() && status(&error) == Some(416) => {
                return Ok(Got::Found(None));
            }
            Err(error) => {
                self.failed(key, error)?;
                return Ok(Got::Missing);
            }
        };
        let tag = found
            .e_tag()
            .filter(|tag| !tag.is_empty())
            .map(|tag| Tag(tag.to_string()));
        while let Some(bytes) = found
            .body
            .try_next()
            .await
            .map_err(|error| Error::Io(io::Error::other(error.to_string())))?
        {
            to.write_all(&bytes)?;
        }
        Ok(Got::Found(tag))
    }
}

/// What is said of an object besides, as S3 takes it: each name is sent as
/// the header `x-amz-meta-<name>`, and S3 answers with the same.
fn said(meta: &Meta) -> Option<HashMap<String, String>> {
    (!meta.metadata.is_empty()).then(|| meta.metadata.clone().into_iter().collect())
}

/// `text` as it is written in a URL's path: every byte but letters, digits,
/// `-`, `.`, `_`, `~` and `/` as `%` and two hexadecimal digits.
fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The region a bucket is in, which S3 says to anybody who asks.
fn region_of(bucket: &str) -> std::result::Result<String, String> {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        // the certificates the machine trusts, as a web server is read with
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(crate::https::roots())
                .build(),
        )
        .build()
        .new_agent();
    let response = agent
        .head(format!("https://s3.amazonaws.com/{bucket}"))
        .call()
        .map_err(|error| format!("names a bucket whose region could not be determined: {error}"))?;
    if response.status().as_u16() == 404 {
        return Err("names a bucket that does not exist".to_string());
    }
    response
        .headers()
        .get("x-amz-bucket-region")
        .and_then(|region| region.to_str().ok())
        .map(str::to_string)
        .ok_or_else(|| "names a bucket whose region S3 did not report".to_string())
}

impl Source for S3Store {
    fn read(&self, key: &ObjectKey, to: &mut dyn Write) -> Result<bool> {
        Ok(self.read_versioned(key, None, to)? != Got::Missing)
    }

    fn read_from(&self, key: &ObjectKey, offset: u64, to: &mut dyn Write) -> Result<bool> {
        // an object that is empty has no part to ask for, and is read whole
        let from = (offset > 0).then_some(offset);
        Ok(self.runtime.block_on(self.get(key, None, from, to))? != Got::Missing)
    }

    fn read_versioned(
        &self,
        key: &ObjectKey,
        known: Option<&Tag>,
        to: &mut dyn Write,
    ) -> Result<Got> {
        self.runtime.block_on(self.get(key, known, None, to))
    }

    fn size(&self, key: &ObjectKey) -> Result<Size> {
        self.runtime.block_on(async {
            let request = self
                .client
                .head_object()
                .bucket(&self.bucket)
                .key(self.key(key));
            match request.send().await {
                Ok(found) => Ok(found
                    .content_length()
                    .and_then(|size| u64::try_from(size).ok())
                    .map_or(Size::Unknown, Size::Known)),
                Err(error) => {
                    self.failed(key, error)?;
                    Ok(Size::Missing)
                }
            }
        })
    }

    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
        Ok(self.runtime.block_on(self.head(key))?.and_then(|found| {
            found
                .content_type()
                .filter(|said| !said.is_empty())
                .map(str::to_string)
        }))
    }

    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        // S3 gives each name without the `x-amz-meta-` it is sent with
        Ok(self.runtime.block_on(self.head(key))?.map(|found| {
            let said = found.metadata().cloned().unwrap_or_default();
            said.into_iter().collect()
        }))
    }
}

impl S3Store {
    /// What S3 has of the object under `key` besides its contents, if there
    /// is one.
    async fn head(&self, key: &ObjectKey) -> Result<Option<HeadObjectOutput>> {
        let request = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(self.key(key));
        match request.send().await {
            Ok(found) => Ok(Some(found)),
            Err(error) => {
                self.failed(key, error)?;
                Ok(None)
            }
        }
    }
}

impl Store for S3Store {
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
        meta.check()?;
        self.writable()?;
        let size = std::fs::metadata(from).map_err(io_at(from))?.len();
        self.runtime.block_on(async {
            if size > MULTIPART_OVER {
                return self.write_parts(key, from, size, meta).await;
            }
            let body = ByteStream::from_path(from)
                .await
                .map_err(|error| io_at(from)(io::Error::other(error.to_string())))?;
            let request = self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(self.key(key))
                .set_cache_control(meta.cache_control.clone())
                .set_content_type(meta.media_type.clone())
                .set_metadata(said(meta))
                .body(body);
            match request.send().await {
                Ok(_) => Ok(()),
                Err(error) => {
                    self.failed(key, error)?;
                    Err(Error::Io(io::Error::other(format!(
                        "s3://{}/{}: the bucket does not exist",
                        self.bucket,
                        self.key(key)
                    ))))
                }
            }
        })
    }

    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote> {
        meta.check()?;
        self.writable()?;
        self.runtime.block_on(async {
            let body = ByteStream::from_path(from)
                .await
                .map_err(|error| io_at(from)(io::Error::other(error.to_string())))?;
            let request = self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(self.key(key))
                .set_cache_control(meta.cache_control.clone())
                .set_content_type(meta.media_type.clone())
                .set_metadata(said(meta))
                .body(body);
            let request = match when {
                When::Absent => request.if_none_match("*"),
                When::Is(tag) => request.if_match(&tag.0),
            };
            match request.send().await {
                Ok(_) => Ok(Wrote::Written),
                // The condition did not hold: 412. Or another write of the
                // object was under way, 409, which comes to the same.
                // Under `When::Is`, an object that has gone is 404.
                Err(error) if matches!(status(&error), Some(404 | 409 | 412)) => {
                    Ok(Wrote::Conflict)
                }
                Err(error) => {
                    self.failed(key, error)?;
                    Ok(Wrote::Conflict)
                }
            }
        })
    }

    /// S3 makes the copy, with what is said of the object it is a copy of:
    /// its media type and its `Cache-Control`. One of 5 GiB or less is
    /// copied in one request, and a larger one in parts of 1 GiB.
    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
        self.writable()?;
        self.runtime.block_on(async {
            // what there is of the object says whether there is one, and how
            // it is to be copied
            let request = self
                .client
                .head_object()
                .bucket(&self.bucket)
                .key(self.key(from));
            let found = match request.send().await {
                Ok(found) => found,
                Err(error) => {
                    self.failed(from, error)?;
                    return Ok(false);
                }
            };
            if from == to {
                return Ok(true);
            }
            let size = found
                .content_length()
                .and_then(|size| u64::try_from(size).ok())
                .unwrap_or(0);
            if size > COPY_PARTS_OVER {
                self.copy_parts(from, to, &found, COPY_PART).await?;
                return Ok(true);
            }
            let request = self
                .client
                .copy_object()
                .bucket(&self.bucket)
                .key(self.key(to))
                .copy_source(self.copy_source(from));
            match request.send().await {
                Ok(_) => Ok(true),
                Err(error) => {
                    // the object has gone since it was found
                    self.failed(from, error)?;
                    Ok(false)
                }
            }
        })
    }

    fn delete(&self, key: &ObjectKey) -> Result<()> {
        self.writable()?;
        self.runtime.block_on(async {
            let request = self
                .client
                .delete_object()
                .bucket(&self.bucket)
                .key(self.key(key));
            match request.send().await {
                Ok(_) => Ok(()),
                Err(error) => self.failed(key, error).map(|_| ()),
            }
        })
    }

    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
        self.runtime.block_on(async {
            let mut objects = Vec::new();
            let mut next: Option<String> = None;
            loop {
                let request = self
                    .client
                    .list_objects_v2()
                    .bucket(&self.bucket)
                    .prefix(self.key(prefix))
                    .set_continuation_token(next.take());
                let page = match request.send().await {
                    Ok(page) => page,
                    Err(error) => {
                        self.failed(prefix, error)?;
                        return Ok(objects);
                    }
                };
                for object in page.contents() {
                    // what the bucket has under a name that is no key is no
                    // object of the store
                    let Some(key) = object
                        .key()
                        .and_then(|key| key.strip_prefix(&self.prefix))
                        .and_then(|key| key.parse::<ObjectKey>().ok())
                    else {
                        continue;
                    };
                    let modified = object
                        .last_modified()
                        .and_then(|at| SystemTime::try_from(*at).ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    objects.push(Object {
                        key,
                        size: u64::try_from(object.size().unwrap_or(0)).unwrap_or(0),
                        modified,
                    });
                }
                match page.next_continuation_token() {
                    Some(token) => next = Some(token.to_string()),
                    None => break,
                }
            }
            objects.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(objects)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{S3Credentials, S3Store, encoded};
    use crate::{Meta, ObjectKey, Source, Store, When, Wrote};

    #[test]
    fn what_a_copy_is_made_of_is_written_as_a_path() {
        assert_eq!(encoded("bucket/a/b-c_d.e~f"), "bucket/a/b-c_d.e~f");
        assert_eq!(
            encoded("bucket/a b/c+d@e?f#g%h/\u{e9}"),
            "bucket/a%20b/c%2Bd%40e%3Ff%23g%25h/%C3%A9"
        );
    }

    /// A copy in parts is of objects larger than 5 GiB, which a test does
    /// not write: the parts are made small here, and the copy is the same.
    ///
    ///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored
    #[test]
    #[ignore = "reaches S3"]
    fn an_object_is_copied_in_parts() {
        let bucket = std::env::var("OSTORE_S3_TEST").expect("OSTORE_S3_TEST names a bucket");
        let at = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let url = format!("{}/tests/parts-{at}", bucket.trim_end_matches('/'));
        let store = S3Store::new(&url, S3Credentials::Ambient).unwrap();
        let k = |text: &str| ObjectKey::new(text).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big");
        // two parts of the least size S3 takes, and a third that is less
        let big: Vec<u8> = (0..(11 << 20) + 17).map(|n: u32| (n % 251) as u8).collect();
        std::fs::write(&file, &big).unwrap();
        store
            .write(&k("a/big"), &file, &Meta::of("application/x-big"))
            .unwrap();

        store.runtime.block_on(async {
            let found = store
                .client
                .head_object()
                .bucket(&store.bucket)
                .key(store.key("a/big"))
                .send()
                .await
                .unwrap();
            store
                .copy_parts(&k("a/big"), &k("b/copy"), &found, 5 << 20)
                .await
                .unwrap();
        });

        let mut back = Vec::new();
        assert!(store.read(&k("b/copy"), &mut back).unwrap());
        assert!(back == big);
        assert_eq!(
            store.media_type(&k("b/copy")).unwrap().as_deref(),
            Some("application/x-big")
        );
        store.delete(&k("a/big")).unwrap();
        store.delete(&k("b/copy")).unwrap();
    }

    /// A store at a path of this test's own under the one that was given.
    fn store(test: &str) -> S3Store {
        let bucket = std::env::var("OSTORE_S3_TEST").expect("OSTORE_S3_TEST names a bucket");
        let at = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let url = format!("{}/tests/{test}-{at}", bucket.trim_end_matches('/'));
        S3Store::new(&url, S3Credentials::Ambient).unwrap()
    }

    /// The `Cache-Control` of the object under `key`, as S3 has it.
    fn cache_control(store: &S3Store, key: &str) -> Option<String> {
        store.runtime.block_on(async {
            let found = store
                .client
                .head_object()
                .bucket(&store.bucket)
                .key(store.key(key))
                .send()
                .await
                .unwrap();
            found.cache_control().map(str::to_string)
        })
    }

    /// How long an object may be kept is whoever writes it's to say: what is
    /// said is the object's `Cache-Control`, a copy has it, and with nothing
    /// said S3 has none.
    ///
    ///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored
    #[test]
    #[ignore = "reaches S3"]
    fn an_object_has_the_cache_control_it_was_written_with() {
        const NEVER_CHANGES: &str = "public, max-age=31536000, immutable";
        let store = store("cache");
        let k = |text: &str| ObjectKey::new(text).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"contents").unwrap();

        store.write(&k("a/none"), &file, &Meta::none()).unwrap();
        assert_eq!(cache_control(&store, "a/none"), None);
        let kept = Meta::of("application/x-kept").cache_control(NEVER_CHANGES);
        store.write(&k("a/kept"), &file, &kept).unwrap();
        assert_eq!(
            cache_control(&store, "a/kept").as_deref(),
            Some(NEVER_CHANGES)
        );
        assert_eq!(
            store.media_type(&k("a/kept")).unwrap().as_deref(),
            Some("application/x-kept")
        );
        let asked = Meta::none().cache_control("no-cache");
        assert_eq!(
            store
                .write_if(&k("a/asked"), &file, &When::Absent, &asked)
                .unwrap(),
            Wrote::Written
        );
        assert_eq!(
            cache_control(&store, "a/asked").as_deref(),
            Some("no-cache")
        );

        // What is said of an object besides is its metadata in S3, under the
        // names it was said under, and a copy has it.
        let said = Meta::none()
            .with("docker-content-digest", "sha256:0a1b2c")
            .with("built-by", "a b");
        let metadata = |key: &str| {
            let found = store.runtime.block_on(async {
                store
                    .client
                    .head_object()
                    .bucket(&store.bucket)
                    .key(store.key(key))
                    .send()
                    .await
                    .unwrap()
            });
            let mut kept: Vec<(String, String)> = found
                .metadata()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            kept.sort();
            kept
        };
        let both = [
            ("built-by".to_string(), "a b".to_string()),
            (
                "docker-content-digest".to_string(),
                "sha256:0a1b2c".to_string(),
            ),
        ];
        store.write(&k("m/said"), &file, &said).unwrap();
        assert_eq!(metadata("m/said"), both);
        assert!(metadata("a/none").is_empty());
        assert!(store.copy(&k("m/said"), &k("m/copy")).unwrap());
        assert_eq!(metadata("m/copy"), both);
        assert_eq!(
            store
                .write_if(&k("m/if"), &file, &When::Absent, &said)
                .unwrap(),
            Wrote::Written
        );
        assert_eq!(metadata("m/if"), both);
        for key in ["m/said", "m/copy", "m/if"] {
            store.delete(&k(key)).unwrap();
        }

        // an object that is named as a folder has what was said of it too
        let v2 = ObjectKey::folder("api/v2/").unwrap();
        store.write(&v2, &file, &asked).unwrap();
        assert_eq!(
            cache_control(&store, "api/v2/").as_deref(),
            Some("no-cache")
        );
        store.delete(&v2).unwrap();

        // a copy has what the object it is a copy of has, and none where
        // that has none
        assert!(store.copy(&k("a/kept"), &k("b/kept")).unwrap());
        assert_eq!(
            cache_control(&store, "b/kept").as_deref(),
            Some(NEVER_CHANGES)
        );
        assert!(store.copy(&k("a/none"), &k("b/none")).unwrap());
        assert_eq!(cache_control(&store, "b/none"), None);
        // an object that is written again with none has none
        store.write(&k("a/kept"), &file, &Meta::none()).unwrap();
        assert_eq!(cache_control(&store, "a/kept"), None);

        // an object that is written in parts, and one that is copied in parts
        let big = dir.path().join("big");
        std::fs::write(&big, vec![7u8; (65 << 20) + 3]).unwrap();
        let kept = kept.with("docker-content-digest", "sha256:0a1b2c");
        store.write(&k("a/big"), &big, &kept).unwrap();
        assert_eq!(store.metadata(&k("a/big")).unwrap().unwrap(), kept.metadata);
        assert_eq!(
            cache_control(&store, "a/big").as_deref(),
            Some(NEVER_CHANGES)
        );
        store.runtime.block_on(async {
            let found = store
                .client
                .head_object()
                .bucket(&store.bucket)
                .key(store.key("a/big"))
                .send()
                .await
                .unwrap();
            store
                .copy_parts(&k("a/big"), &k("b/big"), &found, 32 << 20)
                .await
                .unwrap();
        });
        assert_eq!(
            cache_control(&store, "b/big").as_deref(),
            Some(NEVER_CHANGES)
        );
        assert_eq!(store.metadata(&k("b/big")).unwrap().unwrap(), kept.metadata);
        assert_eq!(
            store.media_type(&k("b/big")).unwrap().as_deref(),
            Some("application/x-kept")
        );

        for key in [
            "a/none", "a/kept", "a/asked", "a/big", "b/kept", "b/none", "b/big",
        ] {
            store.delete(&k(key)).unwrap();
        }
        assert!(store.list(&crate::Prefix::all()).unwrap().is_empty());
    }
}
