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
use crate::location::{self, shown};
use crate::store::{Got, Meta, Object, Size, Source, Store, Tag, When, Wrote};
use crate::{
    Error, Result,
    error::{io_at, not_taken, read_failed},
};
use aws_credential_types::provider::error::CredentialsError;
use aws_sdk_s3::{
    Client,
    config::{Credentials, ProvideCredentials, Region},
    error::{ProvideErrorMetadata, SdkError},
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
        let (bucket, prefix) = location::bucket(url, "s3")?;
        let bucket = bucket.as_str();
        let shown = shown(url);
        let bad = |why: &str| Error::InvalidStore(format!("{shown:?} {why}"));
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
            // Nothing on the machine says who asks: it has none, and the
            // store is read as anybody may read it. But where something
            // says that it has credentials, and none were loaded, they could
            // not be got: that is said, and is not taken for having none.
            Err(none @ CredentialsError::CredentialsNotLoaded(_))
                if credentials == S3Credentials::Ambient =>
            {
                let var = |name: &str| std::env::var(name).ok();
                if let Some(named) = configured(&var) {
                    return Err(Error::AccessDenied(format!(
                        "{url}: {named} says that this machine has credentials, and none could \
                         be loaded: {}",
                        aws_sdk_s3::error::DisplayErrorContext(&none)
                    )));
                }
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
        failed_at(&self.at(key), self.anonymous, error)
    }

    /// The address of the object under `key`.
    fn at(&self, key: &str) -> String {
        format!("s3://{}/{}", self.bucket, self.key(key))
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

    /// Write a file in parts, each read from the file as it is sent, on the
    /// condition `when` if there is one: S3 holds the whole to it when the
    /// parts are made one object.
    async fn write_parts(
        &self,
        key: &ObjectKey,
        from: &Path,
        size: u64,
        meta: &Meta,
        when: Option<&When>,
    ) -> Result<Wrote> {
        // A condition that does not hold now is not sent the parts to find
        // that out at the end. That it holds at the end is S3's to say.
        if let Some(when) = when {
            let now = self.head(key).await?;
            let holds = match (when, &now) {
                (When::Absent, now) => now.is_none(),
                (When::Is(tag), Some(now)) => now.e_tag() == Some(tag.0.as_str()),
                (When::Is(_), None) => false,
            };
            // An object that is not found, under the condition that it is
            // a version, has gone: unless it is the bucket that has. What
            // there is of an object does not say which, so the bucket is
            // asked, and one that is not there is no condition that did not
            // hold.
            if now.is_none() && *when != When::Absent {
                let bucket = self.client.head_bucket().bucket(&self.bucket);
                if let Err(error) = bucket.send().await
                    && status(&error) == Some(404)
                {
                    return Err(Error::Io(io::Error::other(format!(
                        "{}: the bucket does not exist: s3://{}",
                        self.at(key),
                        self.bucket
                    ))));
                }
            }
            if !holds {
                return Ok(Wrote::Conflict);
            }
        }
        self.send_parts(key, from, size, meta, when).await
    }

    /// Send a file in parts and make them one object, on the condition
    /// `when` if there is one, which S3 is told when the parts are made one.
    async fn send_parts(
        &self,
        key: &ObjectKey,
        from: &Path,
        size: u64,
        meta: &Meta,
        when: Option<&When>,
    ) -> Result<Wrote> {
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
            .set_cache_control(meta.cache())
            .set_content_type(meta.media())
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
            let request = self
                .client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(&object)
                .upload_id(&upload)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                );
            let request = match when {
                Some(When::Absent) => request.if_none_match("*"),
                Some(When::Is(tag)) => request.if_match(&tag.0),
                None => request,
            };
            match (request.send().await, when) {
                (Ok(_), _) => Ok(Wrote::Written),
                (Err(error), Some(when)) => {
                    unwritten(&self.at(key), &self.bucket, self.anonymous, when, error)
                }
                (Err(error), None) => Err(failed(
                    aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
                )),
            }
        };
        let done: Result<Wrote> = sent.await;
        if !matches!(done, Ok(Wrote::Written)) {
            // what was sent of it is not left to be paid for: not where it
            // failed, and not where the condition did not hold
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
        // a tag that S3 could not have given is none the object is: it is
        // read
        if let Some(tag) = known.filter(|tag| tag.is_entity_tag()) {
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
        let at = self.at(key);
        let mut written = 0u64;
        while let Some(bytes) = found
            .body
            .try_next()
            .await
            .map_err(|error| body_failed(&at, written, &error))?
        {
            to.write_all(&bytes)
                .map_err(|error| not_taken(&at, written, error))?;
            written += bytes.len() as u64;
        }
        Ok(Got::Found(tag))
    }
}

/// What a request that failed is, at the address `at`, where `Ok(None)` is
/// an object that is not there.
fn failed_at<E: std::error::Error + 'static>(
    at: &str,
    anonymous: bool,
    error: SdkError<E>,
) -> Result<Option<()>> {
    match status(&error) {
        Some(404) => Ok(None),
        // S3 says this of an object that is not there, to one who may
        // not list the bucket.
        Some(403) if anonymous => Ok(None),
        Some(401 | 403) => Err(Error::AccessDenied(at.to_string())),
        _ => {
            let why = aws_sdk_s3::error::DisplayErrorContext(&error);
            Err(Error::Io(io::Error::other(format!("{at}: {why}"))))
        }
    }
}

/// What a page of a listing that failed is: the `first`, or one after it.
fn page_failed<E: std::error::Error + 'static>(
    at: &str,
    anonymous: bool,
    first: bool,
    error: SdkError<E>,
) -> Result<()> {
    if first {
        // where there is no bucket there is nothing, and what is forbidden
        // to a reader with no credentials is not there
        return failed_at(at, anonymous, error).map(|_| ());
    }
    // A listing is whole or an error: what was gathered is not the list,
    // whatever the page that is missing failed with.
    match status(&error) {
        Some(401 | 403) if !anonymous => Err(Error::AccessDenied(at.to_string())),
        _ => {
            let why = aws_sdk_s3::error::DisplayErrorContext(&error);
            Err(Error::Io(io::Error::other(format!(
                "{at}: a part of the listing could not be read, after its beginning was: {why}"
            ))))
        }
    }
}

/// What a write on a condition that failed is, of the object at `at` in
/// `bucket`: that the condition did not hold, or an error.
fn unwritten<E: ProvideErrorMetadata + std::error::Error + 'static>(
    at: &str,
    bucket: &str,
    anonymous: bool,
    when: &When,
    error: SdkError<E>,
) -> Result<Wrote> {
    match status(&error) {
        // The bucket is not there: S3 says so by name. And where the
        // condition is that there is no object, there is none to be gone:
        // what is not found is the bucket. Nothing will make that condition
        // hold, and it is not said to be one that did not.
        Some(404) if error.code() == Some("NoSuchBucket") || *when == When::Absent => {
            Err(Error::Io(io::Error::other(format!(
                "{at}: the bucket does not exist: s3://{bucket}"
            ))))
        }
        // The object has gone, under the condition that it is a version:
        // 404. The condition did not hold: 412. Or another write of the
        // object was under way, 409, which comes to the same.
        Some(404 | 409 | 412) => Ok(Wrote::Conflict),
        _ => {
            let why = aws_sdk_s3::error::DisplayErrorContext(&error).to_string();
            failed_at(at, anonymous, error)?;
            Err(Error::Io(io::Error::other(format!("{at}: {why}"))))
        }
    }
}

/// The name of what says that the machine has credentials, in what `var`
/// gives of its environment, if anything does.
fn configured(var: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    [
        "AWS_PROFILE",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_ROLE_ARN",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    ]
    .into_iter()
    .find(|name| var(name).is_some_and(|value| !value.is_empty()))
}

/// What a read of the object at `at` that failed part of the way is, after
/// `written` bytes of it were written.
fn body_failed(at: &str, written: u64, why: &dyn fmt::Display) -> Error {
    read_failed(at, written, why)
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
                return self
                    .write_parts(key, from, size, meta, None)
                    .await
                    .map(|_| ());
            }
            let body = ByteStream::from_path(from)
                .await
                .map_err(|error| io_at(from)(io::Error::other(error.to_string())))?;
            let request = self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(self.key(key))
                .set_cache_control(meta.cache())
                .set_content_type(meta.media())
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
        // A tag that S3 could not have given is one the object is not, and
        // S3 is not asked: it reads `*` as any object at all.
        if matches!(when, When::Is(tag) if !tag.is_entity_tag()) {
            return Ok(Wrote::Conflict);
        }
        let size = std::fs::metadata(from).map_err(io_at(from))?.len();
        self.runtime.block_on(async {
            // an object that is written in parts is held to the condition
            // as one that is written in one request is
            if size > MULTIPART_OVER {
                return self.write_parts(key, from, size, meta, Some(when)).await;
            }
            let body = ByteStream::from_path(from)
                .await
                .map_err(|error| io_at(from)(io::Error::other(error.to_string())))?;
            let request = self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(self.key(key))
                .set_cache_control(meta.cache())
                .set_content_type(meta.media())
                .set_metadata(said(meta))
                .body(body);
            let request = match when {
                When::Absent => request.if_none_match("*"),
                When::Is(tag) => request.if_match(&tag.0),
            };
            match request.send().await {
                Ok(_) => Ok(Wrote::Written),
                Err(error) => unwritten(&self.at(key), &self.bucket, self.anonymous, when, error),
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
            let mut first = true;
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
                        page_failed(&self.at(prefix), self.anonymous, first, error)?;
                        return Ok(objects);
                    }
                };
                first = false;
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
    use super::{S3Credentials, S3Store, body_failed, configured, encoded, page_failed, unwritten};
    use aws_sdk_s3::{
        config::http::HttpResponse,
        error::{ErrorMetadata, SdkError},
        operation::{list_objects_v2::ListObjectsV2Error, put_object::PutObjectError},
        primitives::SdkBody,
    };

    /// What S3 answers a write with, as the client has it: a status, and
    /// the code S3 names what is wrong by.
    fn put_answered(status: u16, code: &str) -> SdkError<PutObjectError> {
        let named = ErrorMetadata::builder()
            .code(code)
            .message("refused")
            .build();
        SdkError::service_error(
            PutObjectError::generic(named),
            HttpResponse::new(status.try_into().unwrap(), SdkBody::empty()),
        )
    }

    fn page_answered(status: u16, code: &str) -> SdkError<ListObjectsV2Error> {
        let named = ErrorMetadata::builder()
            .code(code)
            .message("refused")
            .build();
        SdkError::service_error(
            ListObjectsV2Error::generic(named),
            HttpResponse::new(status.try_into().unwrap(), SdkBody::empty()),
        )
    }

    /// A listing is whole or an error: a page after the first that fails is
    /// an error, whatever it failed with, and is not the end of the list.
    #[test]
    fn a_page_after_the_first_that_fails_is_an_error() {
        let at = "s3://bucket/a/";
        // the first page: a bucket that is not there has nothing, and what
        // is forbidden to a reader with no credentials is not there
        page_failed(at, false, true, page_answered(404, "NoSuchBucket")).unwrap();
        page_failed(at, true, true, page_answered(403, "AccessDenied")).unwrap();
        let error = page_failed(at, false, true, page_answered(403, "AccessDenied")).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        // a later page
        for (anonymous, status, code) in [
            (false, 404, "NoSuchBucket"),
            (true, 404, "NoSuchBucket"),
            (true, 403, "AccessDenied"),
            (true, 500, "InternalError"),
        ] {
            let error = page_failed(at, anonymous, false, page_answered(status, code)).unwrap_err();
            assert_eq!(error.code(), "io", "{status} {code}");
            assert!(error.to_string().contains(at), "{error}");
            assert!(error.to_string().contains("part of the listing"), "{error}");
        }
        let error = page_failed(at, false, false, page_answered(403, "AccessDenied")).unwrap_err();
        assert_eq!(error.code(), "access-denied");
    }

    /// A bucket that is gone is an error that names it, and is not a
    /// condition that did not hold: nothing will make it hold.
    #[test]
    fn a_write_on_a_condition_to_a_bucket_that_is_gone_is_an_error() {
        use crate::{Tag, When, Wrote};
        let at = "s3://gone/a/one";
        let is = When::Is(Tag("\"abc\"".to_string()));
        for when in [When::Absent, is.clone()] {
            let error =
                unwritten(at, "gone", false, &when, put_answered(404, "NoSuchBucket")).unwrap_err();
            assert_eq!(error.code(), "io", "{when:?}");
            assert!(error.to_string().contains("s3://gone"), "{error}");
            assert!(
                error.to_string().contains("bucket does not exist"),
                "{error}"
            );
        }
        // there is no object to be gone where the condition is that there
        // is none: a 404 is of the bucket
        let error = unwritten(
            at,
            "gone",
            false,
            &When::Absent,
            put_answered(404, "NotFound"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "io");
        // the object's own: gone, another version, or written meanwhile
        assert_eq!(
            unwritten(at, "b", false, &is, put_answered(404, "NoSuchKey")).unwrap(),
            Wrote::Conflict
        );
        for when in [When::Absent, is.clone()] {
            for (status, code) in [
                (412, "PreconditionFailed"),
                (409, "ConditionalRequestConflict"),
            ] {
                assert_eq!(
                    unwritten(at, "b", false, &when, put_answered(status, code)).unwrap(),
                    Wrote::Conflict,
                    "{when:?} {status}"
                );
            }
        }
        let error = unwritten(at, "b", false, &is, put_answered(403, "AccessDenied")).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        let error = unwritten(at, "b", false, &is, put_answered(500, "InternalError")).unwrap_err();
        assert_eq!(error.code(), "io");
    }

    /// What says that a machine has credentials: they are then had, or it
    /// is an error, and the store is not read as anybody may read it.
    #[test]
    fn credentials_that_are_named_are_not_none() {
        let with = |set: &[(&str, &str)]| {
            let set: Vec<(String, String)> = set
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            configured(&move |name: &str| {
                set.iter()
                    .find(|(named, _)| named == name)
                    .map(|(_, value)| value.clone())
            })
        };
        assert_eq!(with(&[]), None);
        // what says where things are, and not who asks
        assert_eq!(
            with(&[
                ("AWS_REGION", "us-west-2"),
                ("AWS_CONFIG_FILE", "/dev/null"),
                ("AWS_SHARED_CREDENTIALS_FILE", "/dev/null"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
                ("AWS_PROFILE", ""),
            ]),
            None
        );
        for name in [
            "AWS_PROFILE",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_ROLE_ARN",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        ] {
            assert_eq!(with(&[(name, "x")]), Some(name));
        }
    }

    /// A read that fails part of the way says what it was reading, and how
    /// much of it had been written.
    #[test]
    fn a_read_that_fails_part_of_the_way_says_where_it_was() {
        let error = body_failed("s3://bucket/a/one", 4096, &"connection reset");
        assert_eq!(error.code(), "io");
        let said = error.to_string();
        assert!(said.contains("s3://bucket/a/one"), "{said}");
        assert!(said.contains("4096 bytes"), "{said}");
        assert!(said.contains("connection reset"), "{said}");
    }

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
    ///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored s3::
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

    /// S3 holds an object that is written in parts to the condition it is
    /// written on, when the parts are made one: what did not hold by then is
    /// a conflict, and the parts are not left behind.
    ///
    ///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored s3::
    #[test]
    #[ignore = "reaches S3"]
    fn an_object_in_parts_is_written_on_a_condition() {
        use crate::{Got, Tag};
        let store = store("parts-if");
        let k = |text: &str| ObjectKey::new(text).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let none = Meta::none();
        // the parts are sent whatever the object is by now, as they are
        // where it changes while they are sent
        let send = |key: &str, from: &std::path::Path, when: When| {
            let size = std::fs::metadata(from).unwrap().len();
            store
                .runtime
                .block_on(store.send_parts(&k(key), from, size, &none, Some(&when)))
                .unwrap()
        };
        let read = |key: &str| {
            let mut out = Vec::new();
            let got = store.read_versioned(&k(key), None, &mut out).unwrap();
            (got, out)
        };

        assert_eq!(send("a/one", &first, When::Absent), Wrote::Written);
        assert_eq!(send("a/one", &second, When::Absent), Wrote::Conflict);
        let (Got::Found(Some(tag)), contents) = read("a/one") else {
            panic!()
        };
        assert_eq!(contents, b"first");
        let stale = Tag("\"00000000000000000000000000000000\"".to_string());
        assert_eq!(
            send("a/one", &second, When::Is(stale.clone())),
            Wrote::Conflict
        );
        assert_eq!(read("a/one").1, b"first");
        assert_eq!(
            send("a/one", &second, When::Is(tag.clone())),
            Wrote::Written
        );
        assert_eq!(read("a/one").1, b"second");
        assert_eq!(send("a/one", &first, When::Is(tag)), Wrote::Conflict);
        // an object that has gone is not written on the condition that it
        // is a version
        assert_eq!(
            send("a/gone", &first, When::Is(stale.clone())),
            Wrote::Conflict
        );
        assert_eq!(store.size(&k("a/gone")).unwrap(), crate::Size::Missing);
        // Nor where that is found out before the parts are sent: the bucket
        // is asked whether it is the one that has gone, and it is there.
        let before = store
            .runtime
            .block_on(store.write_parts(&k("a/gone"), &first, 5, &none, Some(&When::Is(stale))))
            .unwrap();
        assert_eq!(before, Wrote::Conflict);

        // nothing that was sent and not made an object is left to be paid for
        let left = store.runtime.block_on(async {
            store
                .client
                .list_multipart_uploads()
                .bucket(&store.bucket)
                .prefix(&store.prefix)
                .send()
                .await
                .unwrap()
        });
        assert!(left.uploads().is_empty(), "{:?}", left.uploads());
        store.delete(&k("a/one")).unwrap();
        assert!(store.list(&crate::Prefix::all()).unwrap().is_empty());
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
    ///     OSTORE_S3_TEST=s3://bucket/path cargo test --features s3 --lib -- --ignored s3::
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
        // an empty media type and an empty `Cache-Control` are none: S3 is
        // told neither, and has what it has for an object with none
        let mut empty = Meta::none();
        empty.media_type = Some(String::new());
        empty.cache_control = Some(String::new());
        store.write(&k("a/empty"), &file, &empty).unwrap();
        assert_eq!(cache_control(&store, "a/empty"), None);
        assert_eq!(
            store.media_type(&k("a/empty")).unwrap(),
            store.media_type(&k("a/none")).unwrap()
        );
        store.delete(&k("a/empty")).unwrap();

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
