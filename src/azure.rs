//! A store in a container of Azure Blob Storage.
//!
//! It is the store an S3 bucket is, kept by Microsoft: the same objects
//! under the same keys, read and written the same way. Azure has one name
//! more than a bucket has: a container is in a storage account, and both
//! are in the address, `az://account/container/path`, so that nothing about
//! the store is configured.
//!
//! An object that changes is told from its next version by its ETag: that is its [`Tag`]. It is written on the condition that it
//! is the one that was read, or that there is none.
//!
//! The client is Microsoft's own, which is asynchronous. It is driven from
//! here on a runtime of this store's, so that what uses a store need not be.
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
use azure_core::{
    credentials::{Secret, TokenCredential},
    http::{Etag, RequestContent, Url},
};
use azure_identity::{
    AzureCliCredential, ClientSecretCredential, ManagedIdentityCredential,
    WorkloadIdentityCredential,
};
use azure_storage_blob::{
    BlobClient, BlobContainerClient,
    models::{
        BlobClientDownloadOptions, BlobClientGetPropertiesResultHeaders,
        BlobClientStartCopyFromUrlResultHeaders, BlobContainerClientListBlobsOptions,
        BlockBlobClientUploadOptions, CopyStatus, HttpRange,
    },
    stream::tokio::FileStream,
};
use futures_util::StreamExt;
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::runtime::Runtime;

/// What a store in Blob Storage is used with.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum AzureCredentials {
    /// What the machine has, as Microsoft's tools find it: a service
    /// principal in `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and
    /// `AZURE_CLIENT_SECRET`, a workload identity, a managed identity, or
    /// what `az login` set up. With none at all, a store is read as anybody
    /// may read it, and is not written.
    #[default]
    Ambient,
    /// A service principal, by its secret.
    ClientSecret {
        /// The tenant the principal is in.
        tenant: String,
        /// The principal's client id.
        client: String,
        /// Its secret.
        secret: String,
    },
}

// A secret is not written out, whoever asks.
impl fmt::Debug for AzureCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AzureCredentials::Ambient => f.write_str("Ambient"),
            AzureCredentials::ClientSecret { .. } => f.write_str("ClientSecret(redacted)"),
        }
    }
}

/// What a token is asked for.
const SCOPE: &str = "https://storage.azure.com/.default";
/// How long is waited to find whether the machine has an identity of its
/// own, where nothing else says who is asking: a machine that is not at
/// Azure has nobody to answer.
const ASKING: Duration = Duration::from_secs(3);
/// How long is waited for credentials that are there to be made good: a
/// token is asked of Microsoft for them.
const MAKING_GOOD: Duration = Duration::from_secs(60);
/// How long is waited for a copy that Blob Storage has not finished when it
/// answers, and how long between asking whether it has.
const COPYING: Duration = Duration::from_secs(600);
const ASKING_AGAIN: Duration = Duration::from_millis(500);

/// A store in a container.
pub struct AzureStore {
    runtime: Runtime,
    /// The container.
    container: BlobContainerClient,
    /// The storage account's name.
    account: String,
    /// The container's name.
    name: String,
    /// What every key begins with: empty, or parts with a `/` after each.
    prefix: String,
    /// Whether nothing says who is asking.
    anonymous: bool,
}

impl fmt::Debug for AzureStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AzureStore(az://{}/{}/{})",
            self.account, self.name, self.prefix
        )
    }
}

/// What a request that failed was answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// There is no such object, or no such container.
    Missing,
    /// The object is the one that was said, and was not sent.
    Unchanged,
    /// A condition the request was made on did not hold.
    Unmet,
    /// Whoever asks may not.
    Denied,
    /// Anything else.
    Other,
}

/// Whether a read that was answered with `answer` is an error to say, and
/// not an object that is not there: one that a condition did not hold,
/// where whoever reads has credentials.
fn refuses_a_read(answer: Answer, anonymous: bool) -> bool {
    answer == Answer::Unmet && !anonymous
}

fn answer(error: &azure_core::Error) -> Answer {
    match error.http_status().map(u16::from) {
        Some(404) => Answer::Missing,
        Some(304) => Answer::Unchanged,
        // 409 is what a blob that is there answers a write that was to be
        // the first
        Some(412 | 409) => Answer::Unmet,
        Some(401 | 403) => Answer::Denied,
        Some(_) => Answer::Other,
        None if matches!(error.kind(), azure_core::error::ErrorKind::Credential) => Answer::Denied,
        None => Answer::Other,
    }
}

/// What a request that failed is, at the address `at`, where `Ok(answer)`
/// is an answer that is no error of its own.
fn failed_at(at: &str, anonymous: bool, error: azure_core::Error) -> Result<Answer> {
    match answer(&error) {
        // Blob Storage says this of an object that is not there, to one
        // who may not list the container.
        Answer::Denied if anonymous => Ok(Answer::Missing),
        // Credentials that could not be made good when the request was
        // made, as a token that could not be renewed: why is kept. It is
        // what the client says of it, which is what Microsoft answered and
        // has no token and no secret in it.
        Answer::Denied if error.http_status().is_none() => {
            Err(Error::AccessDenied(format!("{at}: {error}")))
        }
        Answer::Denied => Err(Error::AccessDenied(at.to_string())),
        Answer::Other => Err(Error::Io(io::Error::other(format!("{at}: {error}")))),
        answer => Ok(answer),
    }
}

/// What a page of a listing that failed is: the `first`, or one after it.
fn page_failed(at: &str, anonymous: bool, first: bool, error: azure_core::Error) -> Result<()> {
    if first {
        // where there is no container there is nothing, and what is
        // forbidden to a reader with no credentials is not there
        if refuses_a_read(answer(&error), anonymous) {
            return Err(Error::Io(io::Error::other(format!("{at}: {error}"))));
        }
        return failed_at(at, anonymous, error).map(|_| ());
    }
    // A listing is whole or an error: what was gathered is not the list,
    // whatever the page that is missing failed with.
    match answer(&error) {
        Answer::Denied if !anonymous => failed_at(at, anonymous, error).map(|_| ()),
        _ => Err(Error::Io(io::Error::other(format!(
            "{at}: a part of the listing could not be read, after its beginning was: {error}"
        )))),
    }
}

/// What a write on a condition that was answered with `answer` did, of the
/// object at `at`: `absent` is that the condition was that there is none.
fn conditional(at: &str, absent: bool, answer: Answer) -> Result<Wrote> {
    match answer {
        // Where the condition is that there is no object, there is none to
        // be gone: what is not found is the container. Nothing will make
        // that condition hold, and it is not said to be one that did not.
        Answer::Missing if absent => Err(gone(at)),
        // the condition did not hold, or the object has gone
        Answer::Unmet | Answer::Missing | Answer::Unchanged => Ok(Wrote::Conflict),
        _ => Ok(Wrote::Written),
    }
}

/// What writing the object at `at` is, where its container is not there.
fn gone(at: &str) -> Error {
    Error::Io(io::Error::other(format!(
        "{at}: the container does not exist"
    )))
}

/// Whether `error` is that the container is not there, which Blob Storage
/// says by name.
fn container_gone(error: &azure_core::Error) -> bool {
    match error.kind() {
        azure_core::error::ErrorKind::HttpResponse {
            status, error_code, ..
        } => u16::from(*status) == 404 && error_code.as_deref() == Some("ContainerNotFound"),
        _ => false,
    }
}

/// Whether an identity of the machine's own that could not be had, with
/// `error`, is one it has and that could not be got, and not one it does
/// not have.
fn cannot_be_got(error: &azure_core::Error) -> bool {
    // It answered that it cannot say now: it is changing, it is asked too
    // much, or it has failed. A machine that has no identity is answered
    // that none is assigned, 400, and anything else that answers so is not
    // the service: another cloud's has the same address. Where nothing
    // answers, the machine is not at Azure.
    matches!(machine_answered(error), Some(408 | 410 | 429 | 500..=599))
}

/// The status a metadata service answered with, where asking it for a
/// token failed with `error` and it was one that answered: the client says
/// that a credential failed, and what it failed with is under that.
fn machine_answered(error: &azure_core::Error) -> Option<u16> {
    if let Some(status) = error.http_status() {
        return Some(u16::from(status));
    }
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        if let Some(status) = inner
            .downcast_ref::<azure_core::Error>()
            .and_then(|error| error.http_status())
        {
            return Some(u16::from(status));
        }
        source = inner.source();
    }
    None
}

/// A name of metadata as Blob Storage has it. Blob Storage takes letters,
/// digits and `_` in a name, and no `-`: each `-` is written `_`. So the
/// name `docker-content-digest` is kept as `docker_content_digest`, and is
/// answered as the header `x-ms-meta-docker_content_digest`.
fn name_to(name: &str) -> String {
    name.replace('-', "_")
}

/// The name that Blob Storage has as `kept`: each `_` is a `-`. A name that
/// is given here has no `_` in it, so the one it was is the one this gives.
/// Blob Storage gives a name in the case it was written in, and takes it in
/// any: it is given in lower case, as every name here is.
fn name_from(kept: &str) -> String {
    kept.replace('_', "-").to_ascii_lowercase()
}

/// What is said of an object besides, as Blob Storage takes it.
fn said(meta: &Meta) -> Option<HashMap<String, String>> {
    (!meta.metadata.is_empty()).then(|| {
        meta.metadata
            .iter()
            .map(|(name, value)| (name_to(name), value.clone()))
            .collect()
    })
}

fn set(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Whether `az login` has been done here: what it keeps names a
/// subscription. One that was logged out of names none.
fn logged_in() -> bool {
    let kept = match set("AZURE_CONFIG_DIR") {
        Some(kept) => PathBuf::from(kept),
        None => match std::env::var_os("HOME") {
            Some(home) => Path::new(&home).join(".azure"),
            None => return false,
        },
    };
    let Ok(profile) = std::fs::read_to_string(kept.join("azureProfile.json")) else {
        return false;
    };
    // the tool writes the file with a byte order mark
    serde_json::from_str::<serde_json::Value>(profile.trim_start_matches('\u{feff}'))
        .ok()
        .and_then(|profile| profile.get("subscriptions")?.as_array().map(Vec::len))
        .is_some_and(|subscriptions| subscriptions > 0)
}

impl AzureStore {
    /// The store whose root is at `url`: `az://account/container/path`.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidStore`] unless the URL is `az://`, a storage
    ///   account, a container and a path, with no user, query or fragment.
    /// - [`Error::AccessDenied`] if the machine has credentials that cannot
    ///   be used: ones that are wrong or have run out are not taken for
    ///   none.
    pub fn new(url: &str, credentials: AzureCredentials) -> Result<AzureStore> {
        let (account, name, prefix) = location::azure(url)?;
        let shown = shown(url);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let denied = |why: String| Error::AccessDenied(format!("{shown}: {why}"));
        let built = |made: azure_core::Result<Arc<dyn TokenCredential>>| {
            made.map_err(|error| denied(error.to_string()))
        };
        // Credentials are asked for now, so that having none is known, and
        // having ones that cannot be used is said and not taken for none.
        let found: Option<Arc<dyn TokenCredential>> = runtime.block_on(async {
            // why a credential could not be had, and the error it failed
            // with where asking for it failed
            let asked = |credential: Arc<dyn TokenCredential>, limit: Duration| async move {
                let token = credential.get_token(&[SCOPE], None);
                match tokio::time::timeout(limit, token).await {
                    Ok(Ok(_)) => Ok(credential),
                    Ok(Err(error)) => Err((error.to_string(), Some(error))),
                    Err(_) => Err(("no answer when asking for credentials".to_string(), None)),
                }
            };
            let usable = |credential: Arc<dyn TokenCredential>, limit: Duration| async move {
                asked(credential, limit).await.map_err(|(why, _)| why)
            };
            let secret = |tenant: &str, client: String, secret: String| {
                built(
                    ClientSecretCredential::new(tenant, client, Secret::new(secret), None)
                        .map(|made| made as Arc<dyn TokenCredential>),
                )
            };
            // what says who is asking, in the order Microsoft's tools look
            let said = match &credentials {
                AzureCredentials::ClientSecret {
                    tenant,
                    client,
                    secret: of,
                } => Some(secret(tenant, client.clone(), of.clone())?),
                AzureCredentials::Ambient => {
                    let principal = (
                        set("AZURE_TENANT_ID"),
                        set("AZURE_CLIENT_ID"),
                        set("AZURE_CLIENT_SECRET"),
                    );
                    if let (Some(tenant), Some(client), Some(of)) = principal {
                        Some(secret(&tenant, client, of)?)
                    } else if set("AZURE_FEDERATED_TOKEN_FILE").is_some() {
                        Some(built(
                            WorkloadIdentityCredential::new(None)
                                .map(|made| made as Arc<dyn TokenCredential>),
                        )?)
                    } else if set("IDENTITY_ENDPOINT").is_some() || set("MSI_ENDPOINT").is_some() {
                        // a service of Azure's that gives what runs in it an
                        // identity says so
                        Some(built(
                            ManagedIdentityCredential::new(None)
                                .map(|made| made as Arc<dyn TokenCredential>),
                        )?)
                    } else if logged_in() {
                        Some(built(
                            AzureCliCredential::new(None)
                                .map(|made| made as Arc<dyn TokenCredential>),
                        )?)
                    } else {
                        None
                    }
                }
            };
            match said {
                Some(said) => Ok(Some(usable(said, MAKING_GOOD).await.map_err(denied)?)),
                // What is left is the identity of a machine at Azure: one
                // that does not answer is no credentials, and the store is
                // read as anybody may read it.
                None => match ManagedIdentityCredential::new(None) {
                    Ok(machine) => match asked(machine, ASKING).await {
                        Ok(found) => Ok::<_, Error>(Some(found)),
                        // But a machine whose metadata service says that it
                        // cannot give a token now has an identity, and it
                        // could not be got: that is said, and is not taken
                        // for having none.
                        Err((why, Some(error))) if cannot_be_got(&error) => Err(denied(format!(
                            "the identity of this machine could not be got from its metadata \
                             service: {why}"
                        ))),
                        Err(_) => Ok(None),
                    },
                    Err(_) => Ok(None),
                },
            }
        })?;
        let failed =
            |error: &dyn fmt::Display| Error::Io(io::Error::other(format!("{shown}: {error}")));
        let mut at = Url::parse(&format!("https://{account}.blob.core.windows.net"))
            .map_err(|error| failed(&error))?;
        at.path_segments_mut()
            .map_err(|()| failed(&"is no address of a container"))?
            .push(&name);
        let anonymous = found.is_none();
        let container =
            BlobContainerClient::new(at, found, None).map_err(|error| failed(&error))?;
        Ok(AzureStore {
            runtime,
            container,
            account,
            name,
            prefix,
            anonymous,
        })
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    fn blob(&self, key: &str) -> BlobClient {
        self.container.blob_client(&self.key(key))
    }

    fn at(&self, key: &str) -> String {
        format!("az://{}/{}/{}", self.account, self.name, self.key(key))
    }

    /// What a request that failed is, where `Ok(answer)` is an answer that
    /// is no error of its own: whoever asked says what it means.
    fn failed(&self, key: &str, error: azure_core::Error) -> Result<Answer> {
        failed_at(&self.at(key), self.anonymous, error)
    }

    fn writable(&self) -> Result<()> {
        match self.anonymous {
            true => Err(Error::NoCredentials(format!(
                "az://{}/{}: no credentials available for writing",
                self.account, self.name
            ))),
            false => Ok(()),
        }
    }

    /// What a read that failed is, as [`Self::failed`] says what a request
    /// that failed is, but for an answer that a condition did not hold. A
    /// read is made on no condition that could fail to hold, so that answer
    /// is Blob Storage refusing it for a reason of its own, and is said: it is
    /// not taken for there being no object. To a reader with no credentials
    /// it is no object, as what is denied is.
    fn unread(&self, key: &str, error: azure_core::Error) -> Result<Answer> {
        match refuses_a_read(answer(&error), self.anonymous) {
            true => Err(self.refused(key, &error)),
            false => self.failed(key, error),
        }
    }

    /// What a request that was refused is, where it was made on no
    /// condition that could fail to hold: nothing was done, and that is
    /// said, and not taken for an answer.
    fn refused(&self, key: &str, error: &azure_core::Error) -> Error {
        Error::Io(io::Error::other(format!("{}: {error}", self.at(key))))
    }

    /// Write the file at `from` under `key`, on the condition `when`.
    async fn put(
        &self,
        key: &ObjectKey,
        from: &Path,
        when: Option<&When>,
        meta: &Meta,
    ) -> Result<Answer> {
        let file = tokio::fs::File::open(from).await.map_err(io_at(from))?;
        let unreadable = |error: azure_core::Error| {
            Error::Io(io::Error::other(format!("{}: {error}", from.display())))
        };
        // the file is read as it is sent, and again from where a part of it
        // has to be sent again
        let body = FileStream::builder(file)
            .build()
            .await
            .map_err(unreadable)?;
        let mut options = BlockBlobClientUploadOptions {
            blob_cache_control: meta.cache(),
            blob_content_type: meta.media(),
            metadata: said(meta),
            ..Default::default()
        };
        match when {
            Some(When::Absent) => options.if_none_match = Some(Etag::from("*")),
            Some(When::Is(tag)) => options.if_match = Some(Etag::from(tag.0.as_str())),
            None => {}
        }
        let content: RequestContent<_, _> = azure_core::http::Body::from(body).into();
        match self.blob(key).upload(content, Some(options)).await {
            Ok(_) => Ok(Answer::Other),
            // A write on no condition that is answered as if one had not
            // held was not done: a blob that is leased, or one that a
            // policy keeps as it is.
            Err(error)
                if when.is_none()
                    && matches!(answer(&error), Answer::Unmet | Answer::Unchanged) =>
            {
                Err(self.refused(key, &error))
            }
            // A container that is not there is no condition that did not
            // hold: Blob Storage says which it is by name.
            Err(error) if when.is_some() && container_gone(&error) => Err(gone(&self.at(key))),
            Err(error) => self.failed(key, error),
        }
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
        let options = BlobClientDownloadOptions {
            // a tag that Blob Storage could not have given is none the
            // object is: it is read
            if_none_match: known
                .filter(|tag| tag.is_entity_tag())
                .map(|tag| Etag::from(tag.0.as_str())),
            range: from.map(HttpRange::from_offset),
            ..Default::default()
        };
        let found = match self.blob(key).download(Some(options)).await {
            Ok(found) => found,
            // The object ends before where the part was to begin: it is
            // there, and there is nothing of it to write.
            Err(error) if from.is_some() && error.http_status().map(u16::from) == Some(416) => {
                return Ok(Got::Found(None));
            }
            Err(error) => {
                return match self.unread(key, error)? {
                    Answer::Unchanged => Ok(Got::Unchanged),
                    _ => Ok(Got::Missing),
                };
            }
        };
        let tag = found.properties.etag.map(|etag| Tag(etag.to_string()));
        let mut body = found.body;
        let at = self.at(key);
        let mut written = 0u64;
        while let Some(bytes) = body.next().await {
            let bytes = bytes.map_err(|error| read_failed(&at, written, &error))?;
            to.write_all(&bytes)
                .map_err(|error| not_taken(&at, written, error))?;
            written += bytes.len() as u64;
        }
        Ok(Got::Found(tag))
    }
}

impl Source for AzureStore {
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
            match self.blob(key).get_properties(None).await {
                Ok(found) => Ok(match found.content_length() {
                    Ok(Some(size)) => Size::Known(size),
                    _ => Size::Unknown,
                }),
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(Size::Missing)
                }
            }
        })
    }

    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
        self.runtime.block_on(async {
            match self.blob(key).get_properties(None).await {
                Ok(found) => Ok(found
                    .content_type()
                    .ok()
                    .flatten()
                    .filter(|said| !said.is_empty())),
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(None)
                }
            }
        })
    }

    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        self.runtime.block_on(async {
            match self.blob(key).get_properties(None).await {
                Ok(found) => {
                    let kept = found
                        .metadata()
                        .map_err(|error| self.refused(key, &error))?;
                    Ok(Some(
                        kept.into_iter()
                            .map(|(name, value)| (name_from(&name), value))
                            .collect(),
                    ))
                }
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(None)
                }
            }
        })
    }
}

impl Store for AzureStore {
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
        meta.check()?;
        self.writable()?;
        self.runtime.block_on(async {
            match self.put(key, from, None, meta).await? {
                Answer::Missing => Err(Error::Io(io::Error::other(format!(
                    "{}: the container does not exist",
                    self.at(key)
                )))),
                _ => Ok(()),
            }
        })
    }

    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote> {
        meta.check()?;
        self.writable()?;
        // A tag that Blob Storage could not have given is one the object is
        // not, and Blob Storage is not asked: it reads `*` as any object at
        // all.
        if matches!(when, When::Is(tag) if !tag.is_entity_tag()) {
            return Ok(Wrote::Conflict);
        }
        self.runtime.block_on(async {
            let answer = self.put(key, from, Some(when), meta).await?;
            conditional(&self.at(key), *when == When::Absent, answer)
        })
    }

    /// Blob Storage makes the copy, from the address of the object in the
    /// same container, with what is said of the object it is a copy of: its
    /// media type and its `Cache-Control`. It may answer before the copy is
    /// made: it is then asked whether it has finished until it has, for ten
    /// minutes at most. Until it has, the object under `to` is there and is
    /// not yet whole.
    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
        self.writable()?;
        // Whether there is an object to copy is asked first: what Blob
        // Storage answers a copy of one that is not there, it answers a copy
        // of one it may not read as well.
        if self.size(from)? == Size::Missing {
            return Ok(false);
        }
        if from == to {
            return Ok(true);
        }
        self.runtime.block_on(async {
            let source = self.blob(from).url().to_string();
            let target = self.blob(to);
            let failed = |why: &dyn fmt::Display| {
                Error::Io(io::Error::other(format!("{}: {why}", self.at(to))))
            };
            let started = match target.start_copy_from_url(source, None).await {
                Ok(started) => started,
                Err(error) => {
                    return match answer(&error) {
                        Answer::Denied => self.failed(to, error).map(|_| false),
                        // a copy is made on no condition, of an object that
                        // was there
                        _ => Err(self.refused(to, &error)),
                    };
                }
            };
            let mut status = started.copy_status().map_err(|error| failed(&error))?;
            let asked = std::time::Instant::now();
            loop {
                match status {
                    Some(CopyStatus::Success) => return Ok(true),
                    Some(CopyStatus::Pending) if asked.elapsed() < COPYING => {}
                    Some(CopyStatus::Pending) => {
                        return Err(failed(&"the copy was not finished after ten minutes"));
                    }
                    Some(other) => {
                        return Err(failed(&format_args!("the copy was not made: {other}")));
                    }
                    None => {
                        return Err(failed(&"the copy was started and nothing says how it went"));
                    }
                }
                tokio::time::sleep(ASKING_AGAIN).await;
                let found = target
                    .get_properties(None)
                    .await
                    .map_err(|error| self.refused(to, &error))?;
                status = found.copy_status().map_err(|error| failed(&error))?;
            }
        })
    }

    fn delete(&self, key: &ObjectKey) -> Result<()> {
        self.writable()?;
        self.runtime.block_on(async {
            match self.blob(key).delete(None).await {
                Ok(_) => Ok(()),
                Err(error) => match answer(&error) {
                    // An object is deleted on no condition: one that could
                    // not be, as one that is leased, was not, and is not
                    // taken for one that is gone.
                    Answer::Unmet | Answer::Unchanged => Err(self.refused(key, &error)),
                    _ => self.failed(key, error).map(|_| ()),
                },
            }
        })
    }

    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
        self.runtime.block_on(async {
            let mut objects = Vec::new();
            let options = BlobContainerClientListBlobsOptions {
                prefix: Some(self.key(prefix)),
                ..Default::default()
            };
            let at = self.at(prefix);
            let mut pages = match self.container.list_blobs(Some(options)) {
                Ok(items) => items.into_pages(),
                Err(error) => {
                    page_failed(&at, self.anonymous, true, error)?;
                    return Ok(objects);
                }
            };
            let mut first = true;
            while let Some(page) = pages.next().await {
                let page = match page.and_then(|page| page.into_model()) {
                    Ok(page) => page,
                    Err(error) => {
                        page_failed(&at, self.anonymous, first, error)?;
                        return Ok(objects);
                    }
                };
                first = false;
                for blob in page.blob_items {
                    // what the container has under a name that is no key is
                    // no object of the store
                    let Some(key) = blob
                        .name
                        .as_deref()
                        .and_then(|name| name.strip_prefix(&self.prefix))
                        .and_then(|key| key.parse::<ObjectKey>().ok())
                    else {
                        continue;
                    };
                    let properties = blob.properties.unwrap_or_default();
                    objects.push(Object {
                        key,
                        size: properties.content_length.unwrap_or(0),
                        modified: properties
                            .last_modified
                            .map_or(SystemTime::UNIX_EPOCH, SystemTime::from),
                    });
                }
            }
            objects.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(objects)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Answer, answer, cannot_be_got, conditional, container_gone, failed_at, name_from, name_to,
        page_failed, refuses_a_read,
    };
    use crate::Wrote;
    use azure_core::{error::ErrorKind, http::StatusCode};
    use std::path::PathBuf;

    /// A case: a name of metadata as it is `written`, with the header Blob
    /// Storage answers it as, or a header as it is `read`, with the name it
    /// is.
    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Case {
        name: String,
        /// `written` or `read`.
        way: String,
        /// The name, where it is written, and the header, where it is read.
        given: String,
        expect: Expect,
    }

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Expect {
        result: String,
        /// The header, where a name is written, and the name, where a
        /// header is read.
        gives: String,
    }

    /// The cases, with what is expected of each written out by hand.
    fn cases() -> Vec<Case> {
        let case = |way: &str, name: &str, given: &str, gives: &str| Case {
            name: format!("{way}-{name}"),
            way: way.to_string(),
            given: given.to_string(),
            expect: Expect {
                result: "ok".to_string(),
                gives: gives.to_string(),
            },
        };
        let (w, r) = ("written", "read");
        vec![
            case(w, "a-word", "digest", "x-ms-meta-digest"),
            case(
                w,
                "hyphens",
                "docker-content-digest",
                "x-ms-meta-docker_content_digest",
            ),
            case(w, "digits", "v2-part-10", "x-ms-meta-v2_part_10"),
            case(w, "two-hyphens", "a--b", "x-ms-meta-a__b"),
            case(w, "a-hyphen-at-its-end", "a-", "x-ms-meta-a_"),
            case(w, "a-letter", "a", "x-ms-meta-a"),
            case(r, "a-word", "x-ms-meta-digest", "digest"),
            case(
                r,
                "underscores",
                "x-ms-meta-docker_content_digest",
                "docker-content-digest",
            ),
            case(r, "two-underscores", "x-ms-meta-a__b", "a--b"),
            case(r, "an-underscore-at-its-end", "x-ms-meta-a_", "a-"),
            case(
                r,
                "upper-case",
                "x-ms-meta-Docker_Content_Digest",
                "docker-content-digest",
            ),
            case(r, "a-header-in-upper-case", "X-MS-META-DIGEST", "digest"),
            case(r, "a-hyphen-of-another-writer", "x-ms-meta-a-b", "a-b"),
            case(r, "an-underscore-first", "x-ms-meta-_a", "-a"),
        ]
    }

    /// What Blob Storage answers a name as, and what a header is the name
    /// of: the name is what follows `x-ms-meta-`, in whatever case.
    fn given(case: &Case) -> String {
        const BEGINS: &str = "x-ms-meta-";
        match case.way.as_str() {
            "written" => format!("{BEGINS}{}", name_to(&case.given)),
            "read" => {
                assert!(case.given.to_ascii_lowercase().starts_with(BEGINS));
                name_from(&case.given[BEGINS.len()..])
            }
            other => panic!("{}: {other:?} is no way", case.name),
        }
    }

    fn run(cases: &[Case]) {
        let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), cases.len(), "two cases have one name");
        for case in cases {
            assert_eq!(case.expect.result, "ok", "{}", case.name);
            assert_eq!(given(case), case.expect.gives, "{}", case.name);
            // a name that is written is the name that is read back
            if case.way == "written" {
                let kept = &case.expect.gives["x-ms-meta-".len()..];
                assert_eq!(name_from(kept), case.given, "{}", case.name);
            }
        }
    }

    fn path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/vectors/azure_metadata.json")
    }

    fn written(cases: &[Case]) -> String {
        let lines: Vec<String> = cases
            .iter()
            .map(|case| serde_json::to_string(case).unwrap())
            .collect();
        format!("[\n{}\n]\n", lines.join(",\n"))
    }

    #[test]
    fn a_name_of_metadata_as_blob_storage_has_it() {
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

    ///     cargo test --features azure --lib -- --ignored regenerate_vectors
    #[test]
    #[ignore = "rewrites the vectors"]
    fn regenerate_vectors() {
        std::fs::create_dir_all(path().parent().unwrap()).unwrap();
        std::fs::write(path(), written(&cases())).unwrap();
    }

    fn answered(status: StatusCode) -> Answer {
        let kind = ErrorKind::HttpResponse {
            status,
            error_code: None,
            raw_response: None,
        };
        answer(&azure_core::Error::with_message(kind, "refused"))
    }

    /// A read that Blob Storage refuses with 409 or 412 is said to one with
    /// credentials, and is no object to one with none.
    #[test]
    fn a_read_that_is_refused_is_not_an_object_that_is_not_there() {
        for status in [StatusCode::Conflict, StatusCode::PreconditionFailed] {
            assert_eq!(answered(status), Answer::Unmet);
            assert!(refuses_a_read(answered(status), false), "{status}");
            assert!(!refuses_a_read(answered(status), true), "{status}");
        }
        for status in [
            StatusCode::NotFound,
            StatusCode::NotModified,
            StatusCode::Forbidden,
            StatusCode::InternalServerError,
        ] {
            assert!(!refuses_a_read(answered(status), false), "{status}");
            assert!(!refuses_a_read(answered(status), true), "{status}");
        }
        assert_eq!(answered(StatusCode::NotFound), Answer::Missing);
    }

    /// What Blob Storage answers with, as the client has it: a status, and
    /// the code it names what is wrong by.
    fn refused(status: StatusCode, code: Option<&str>) -> azure_core::Error {
        let kind = ErrorKind::HttpResponse {
            status,
            error_code: code.map(str::to_string),
            raw_response: None,
        };
        azure_core::Error::with_message(kind, "refused")
    }

    /// A listing is whole or an error: a page after the first that fails is
    /// an error, whatever it failed with, and is not the end of the list.
    #[test]
    fn a_page_after_the_first_that_fails_is_an_error() {
        let at = "az://account/container/a/";
        page_failed(at, false, true, refused(StatusCode::NotFound, None)).unwrap();
        page_failed(at, true, true, refused(StatusCode::Forbidden, None)).unwrap();
        let error = page_failed(at, false, true, refused(StatusCode::Forbidden, None)).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        for (anonymous, status) in [
            (false, StatusCode::NotFound),
            (true, StatusCode::NotFound),
            (true, StatusCode::Forbidden),
            (true, StatusCode::Conflict),
            (false, StatusCode::ServiceUnavailable),
        ] {
            let error = page_failed(at, anonymous, false, refused(status, None)).unwrap_err();
            assert_eq!(error.code(), "io", "{status}");
            assert!(error.to_string().contains(at), "{error}");
            assert!(error.to_string().contains("part of the listing"), "{error}");
        }
        let error =
            page_failed(at, false, false, refused(StatusCode::Forbidden, None)).unwrap_err();
        assert_eq!(error.code(), "access-denied");
    }

    /// A container that is gone is an error, and is not a condition that
    /// did not hold: nothing will make it hold.
    #[test]
    fn a_write_on_a_condition_to_a_container_that_is_gone_is_an_error() {
        let at = "az://account/gone/a/one";
        assert!(container_gone(&refused(
            StatusCode::NotFound,
            Some("ContainerNotFound")
        )));
        assert!(!container_gone(&refused(
            StatusCode::NotFound,
            Some("BlobNotFound")
        )));
        assert!(!container_gone(&refused(StatusCode::NotFound, None)));
        assert!(!container_gone(&refused(
            StatusCode::Conflict,
            Some("ContainerNotFound")
        )));
        // where the condition is that there is no object, what is not found
        // is the container
        let error = conditional(at, true, Answer::Missing).unwrap_err();
        assert_eq!(error.code(), "io");
        assert!(error.to_string().contains(at), "{error}");
        assert!(
            error.to_string().contains("container does not exist"),
            "{error}"
        );
        // the object's own
        assert_eq!(
            conditional(at, true, Answer::Unmet).unwrap(),
            Wrote::Conflict
        );
        assert_eq!(
            conditional(at, false, Answer::Unmet).unwrap(),
            Wrote::Conflict
        );
        assert_eq!(
            conditional(at, false, Answer::Missing).unwrap(),
            Wrote::Conflict
        );
        assert_eq!(
            conditional(at, true, Answer::Other).unwrap(),
            Wrote::Written
        );
    }

    /// Credentials that stop being good while a store is used are said with
    /// why, and not with the address alone.
    #[test]
    fn credentials_that_fail_say_why() {
        let lost = azure_core::Error::with_message(
            ErrorKind::Credential,
            "AADSTS700082: the refresh token has expired",
        );
        let error = failed_at("az://account/container/a/one", false, lost).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        let said = error.to_string();
        assert!(said.contains("az://account/container/a/one"), "{said}");
        assert!(said.contains("the refresh token has expired"), "{said}");
        // what Blob Storage denies is said as it was
        let denied = refused(StatusCode::Forbidden, Some("AuthorizationFailure"));
        let error = failed_at("az://account/container/a/one", false, denied).unwrap_err();
        assert_eq!(
            error.to_string(),
            "access denied: az://account/container/a/one"
        );
    }

    /// A metadata service that answers that it cannot say now is not a
    /// machine that has no identity.
    #[test]
    fn an_identity_that_cannot_be_got_is_not_none() {
        // it has none: the service says so, or what answers is not the
        // service, or nothing answers
        for status in [
            StatusCode::BadRequest,
            StatusCode::Unauthorized,
            StatusCode::Forbidden,
            StatusCode::NotFound,
            StatusCode::MethodNotAllowed,
        ] {
            assert!(!cannot_be_got(&refused(status, None)), "{status}");
        }
        let unreachable = azure_core::Error::with_message(ErrorKind::Io, "no route to host");
        assert!(!cannot_be_got(&unreachable));
        // it has one, and it could not be got: the client says that a
        // credential failed, and what it failed with is under that
        let wrapped = |status| {
            azure_core::Error::with_error(
                ErrorKind::Credential,
                refused(status, None),
                "ManagedIdentityCredential authentication failed.",
            )
        };
        assert!(cannot_be_got(&wrapped(StatusCode::ServiceUnavailable)));
        assert!(!cannot_be_got(&wrapped(StatusCode::BadRequest)));
        for status in [
            StatusCode::RequestTimeout,
            StatusCode::Gone,
            StatusCode::TooManyRequests,
            StatusCode::InternalServerError,
            StatusCode::BadGateway,
            StatusCode::ServiceUnavailable,
            StatusCode::GatewayTimeout,
        ] {
            assert!(cannot_be_got(&refused(status, None)), "{status}");
        }
    }
}
