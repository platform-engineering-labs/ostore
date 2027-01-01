//! A store in a Google Cloud Storage bucket.
//!
//! It is the store an S3 bucket is, kept by Google: the same objects under
//! the same keys, read and written the same way. Nothing about the bucket is
//! configured, and where it is is not asked: a bucket's name is enough.
//!
//! An object that changes is told from its next version by its generation, the number Cloud Storage gives each version of an
//! object: that is its [`Tag`]. It is written on the condition that it is
//! the generation that was read, or that there is none.
//!
//! The client is Google's own, which is asynchronous. It is driven from here
//! on a runtime of this store's, so that what uses a store need not be.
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
use google_cloud_auth::{credentials::Credentials, errors::CredentialsError};
use google_cloud_gax::{error::rpc::Code, paginator::Paginator};
use google_cloud_storage::{
    builder_ext::RewriteObjectExt,
    client::{Storage, StorageControl},
    model_ext::ReadRange,
};
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, Write},
    path::Path,
    time::{Duration, SystemTime},
};
use tokio::runtime::Runtime;

/// What a store in Cloud Storage is used with.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum GcsCredentials {
    /// What the machine has, as Google's tools find it: the file
    /// `GOOGLE_APPLICATION_CREDENTIALS` names, what `gcloud` set up for
    /// applications, a workload identity, or the machine's own account
    /// where it runs at Google. With none at all, a store is read as
    /// anybody may read it, and is not written.
    #[default]
    Ambient,
    /// The key of a service account, as the JSON Google gives for one.
    ServiceAccountKey(String),
}

// A secret is not written out, whoever asks.
impl fmt::Debug for GcsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GcsCredentials::Ambient => f.write_str("Ambient"),
            GcsCredentials::ServiceAccountKey(_) => f.write_str("ServiceAccountKey(redacted)"),
        }
    }
}

/// How long is waited to find whether the machine has an account of its
/// own, where nothing else says who is asking: a machine that is not at
/// Google has nobody to answer.
const ASKING: Duration = Duration::from_secs(3);
/// How long is waited for credentials that are there to be made good: a
/// token is asked of Google for them.
const MAKING_GOOD: Duration = Duration::from_secs(60);

/// A store in a bucket.
pub struct GcsStore {
    runtime: Runtime,
    /// What reads and writes objects.
    storage: Storage,
    /// What lists and deletes them, and says what there is of one.
    control: StorageControl,
    /// The bucket, as the client names one: `projects/_/buckets/name`.
    bucket: String,
    /// The bucket's own name.
    name: String,
    /// What every key begins with: empty, or parts with a `/` after each.
    prefix: String,
    /// Whether nothing says who is asking.
    anonymous: bool,
}

impl fmt::Debug for GcsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GcsStore(gs://{}/{})", self.name, self.prefix)
    }
}

/// What a request that failed was answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// There is no such object, or no such bucket.
    Missing,
    /// The object is the generation that was said, and was not sent.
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

/// What an error of the client is. The client answers over HTTP for what
/// reads and writes an object, and over gRPC for the rest, so an error has
/// a status of one kind or of the other.
fn answer(error: &google_cloud_storage::Error) -> Answer {
    if let Some(status) = error.http_status_code() {
        return match status {
            404 => Answer::Missing,
            304 => Answer::Unchanged,
            412 => Answer::Unmet,
            401 | 403 => Answer::Denied,
            _ => Answer::Other,
        };
    }
    match error.status().map(|status| status.code) {
        Some(Code::NotFound) => Answer::Missing,
        Some(Code::FailedPrecondition | Code::Aborted | Code::AlreadyExists) => Answer::Unmet,
        Some(Code::PermissionDenied | Code::Unauthenticated) => Answer::Denied,
        _ if error.is_authentication() => Answer::Denied,
        _ => Answer::Other,
    }
}

/// What a request that failed is, at the address `at`, where `Ok(answer)`
/// is an answer that is no error of its own.
fn failed_at(at: &str, anonymous: bool, error: google_cloud_storage::Error) -> Result<Answer> {
    match answer(&error) {
        // Cloud Storage says this of an object that is not there, to one
        // who may not list the bucket.
        Answer::Denied if anonymous => Ok(Answer::Missing),
        // Credentials that could not be made good when the request was
        // made, as a token that could not be renewed: why is kept. It is
        // what the client says of it, which has no token in it.
        Answer::Denied if error.is_authentication() => {
            Err(Error::AccessDenied(format!("{at}: {error}")))
        }
        Answer::Denied => Err(Error::AccessDenied(at.to_string())),
        Answer::Other => Err(Error::Io(io::Error::other(format!("{at}: {error}")))),
        answer => Ok(answer),
    }
}

/// What a page of a listing that failed is: the `first`, or one after it.
fn page_failed(
    at: &str,
    anonymous: bool,
    first: bool,
    error: google_cloud_storage::Error,
) -> Result<()> {
    if first {
        // where there is no bucket there is nothing, and what is forbidden
        // to a reader with no credentials is not there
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
/// object at `at`.
fn conditional(at: &str, answer: Answer) -> Result<Wrote> {
    match answer {
        // What is not found is the bucket, whatever the condition. An
        // object that is not there, under the condition that it is a
        // generation, is answered as a condition that did not hold, and
        // under the condition that there is none there is none to be gone.
        // Nothing will make a condition hold where there is no bucket, and
        // it is not said to be one that did not.
        Answer::Missing => Err(Error::Io(io::Error::other(format!(
            "{at}: the bucket does not exist"
        )))),
        // the condition did not hold: the object is another generation, is
        // there, or has gone
        Answer::Unmet | Answer::Unchanged => Ok(Wrote::Conflict),
        _ => Ok(Wrote::Written),
    }
}

/// The status a metadata service answered with, where asking it for
/// credentials failed with `error` and it was one that answered.
fn machine_answered(error: &CredentialsError) -> Option<u16> {
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        if let Some(status) = inner
            .downcast_ref::<google_cloud_gax::error::Error>()
            .and_then(|error| error.http_status_code())
        {
            return Some(status);
        }
        source = inner.source();
    }
    None
}

/// Whether credentials of the machine's own that could not be had are
/// ones it has and that could not be got, and not ones it does not have:
/// by the `status` its metadata service answered with, if one answered, and
/// whether the machine `names` a metadata service.
fn cannot_be_got(status: Option<u16>, names: bool) -> bool {
    match status {
        // It answered that it cannot say now: it is asked too much, or it
        // has failed. A machine that has no account is answered that there
        // is none, and anything else that answers so is not the service.
        Some(status) => matches!(status, 408 | 429 | 500..=599),
        // Nothing answered: where the machine says it has a metadata
        // service, it has one, and it could not be reached.
        None => names,
    }
}

/// Whether the machine says where its metadata service is, and so that it
/// has one: `GCE_METADATA_HOST`, which Google's client asks in place of the
/// service's own name.
fn names_a_service() -> bool {
    std::env::var_os("GCE_METADATA_HOST").is_some_and(|host| !host.is_empty())
}

/// Whether the machine has credentials Google's tools would find without
/// asking anything of the network: a file that is named, or the one
/// `gcloud` keeps.
fn has_credentials_file() -> bool {
    if std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS").is_some_and(|path| !path.is_empty()) {
        return true;
    }
    // where Google's client looks for it, and nowhere else
    std::env::var_os("HOME").is_some_and(|home| {
        Path::new(&home)
            .join(".config/gcloud/application_default_credentials.json")
            .is_file()
    })
}

impl GcsStore {
    /// The store whose root is at `url`: `gs://bucket/path`.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidStore`] unless the URL is `gs://`, a bucket
    ///   and a path, with no user, query or fragment.
    /// - [`Error::AccessDenied`] if the machine has credentials that cannot
    ///   be used: ones that are wrong or have run out are not taken for
    ///   none.
    pub fn new(url: &str, credentials: GcsCredentials) -> Result<GcsStore> {
        let (name, prefix) = location::bucket(url, "gs")?;
        let name = name.as_str();
        let shown = shown(url);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let denied = |why: String| Error::AccessDenied(format!("{shown}: {why}"));
        // Credentials are asked for now, so that having none is known, and
        // having ones that cannot be used is said and not taken for none.
        let (found, anonymous) = runtime.block_on(async {
            let anonymous = || google_cloud_auth::credentials::anonymous::Builder::new().build();
            // why credentials could not be had, and the status a metadata
            // service answered with where one did
            let asked = |credentials: Credentials, limit: Duration| async move {
                let headers = credentials.headers(Default::default());
                match tokio::time::timeout(limit, headers).await {
                    Ok(Ok(_)) => Ok(credentials),
                    Ok(Err(error)) => Err((error.to_string(), machine_answered(&error))),
                    Err(_) => Err(("no answer when asking for credentials".to_string(), None)),
                }
            };
            let usable = |credentials: Credentials, limit: Duration| async move {
                asked(credentials, limit).await.map_err(|(why, _)| why)
            };
            match &credentials {
                GcsCredentials::ServiceAccountKey(key) => {
                    let key: serde_json::Value = serde_json::from_str(key)
                        .map_err(|error| denied(format!("the service account key: {error}")))?;
                    let built = google_cloud_auth::credentials::service_account::Builder::new(key)
                        .build()
                        .map_err(|error| denied(error.to_string()))?;
                    Ok((usable(built, MAKING_GOOD).await.map_err(denied)?, false))
                }
                GcsCredentials::Ambient => {
                    let built = google_cloud_auth::credentials::Builder::default().build();
                    match (built, has_credentials_file()) {
                        // a file that is there and cannot be used is said
                        (Err(error), true) => Err(denied(error.to_string())),
                        (Ok(built), true) => {
                            Ok((usable(built, MAKING_GOOD).await.map_err(denied)?, false))
                        }
                        // with no file, what is left is the account of a
                        // machine at Google: one that does not answer is no
                        // credentials, and the store is read as anybody may
                        // read it
                        (Ok(built), false) => match asked(built, ASKING).await {
                            Ok(found) => Ok((found, false)),
                            // But a machine whose metadata service says that
                            // it cannot give them now has them, and they
                            // could not be got: that is said, and is not
                            // taken for having none.
                            Err((why, status)) if cannot_be_got(status, names_a_service()) => {
                                Err(denied(format!(
                                    "the credentials of this machine could not be got from its \
                                     metadata service: {why}"
                                )))
                            }
                            Err(_) => Ok((anonymous(), true)),
                        },
                        (Err(_), false) => Ok((anonymous(), true)),
                    }
                }
            }
        })?;
        let failed =
            |error: &dyn fmt::Display| Error::Io(io::Error::other(format!("{shown}: {error}")));
        let (storage, control) = runtime.block_on(async {
            let storage = Storage::builder()
                .with_credentials(found.clone())
                .build()
                .await
                .map_err(|error| failed(&error))?;
            let control = StorageControl::builder()
                .with_credentials(found)
                .build()
                .await
                .map_err(|error| failed(&error))?;
            Ok::<_, Error>((storage, control))
        })?;
        Ok(GcsStore {
            runtime,
            storage,
            control,
            bucket: format!("projects/_/buckets/{name}"),
            name: name.to_string(),
            prefix,
            anonymous,
        })
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    /// What a request that failed is, where `Ok(answer)` is an answer that
    /// is no error of its own: whoever asked says what it means.
    fn failed(&self, key: &str, error: google_cloud_storage::Error) -> Result<Answer> {
        failed_at(&self.at(key), self.anonymous, error)
    }

    /// The address of the object under `key`.
    fn at(&self, key: &str) -> String {
        format!("gs://{}/{}", self.name, self.key(key))
    }

    fn writable(&self) -> Result<()> {
        match self.anonymous {
            true => Err(Error::NoCredentials(format!(
                "gs://{}: no credentials available for writing",
                self.name
            ))),
            false => Ok(()),
        }
    }

    /// What a read that failed is, as [`Self::failed`] says what a request
    /// that failed is, but for an answer that a condition did not hold. A
    /// read is made on no condition that could fail to hold, so that answer
    /// is Cloud Storage refusing it for a reason of its own, and is said: it is
    /// not taken for there being no object. To a reader with no credentials
    /// it is no object, as what is denied is.
    fn unread(&self, key: &str, error: google_cloud_storage::Error) -> Result<Answer> {
        match refuses_a_read(answer(&error), self.anonymous) {
            true => Err(self.refused(key, &error)),
            false => self.failed(key, error),
        }
    }

    /// What a request that was refused is, where it was made on no
    /// condition that could fail to hold: nothing was done, and that is
    /// said, and not taken for an answer.
    fn refused(&self, key: &str, error: &google_cloud_storage::Error) -> Error {
        Error::Io(io::Error::other(format!(
            "gs://{}/{}: {error}",
            self.name,
            self.key(key)
        )))
    }

    /// Write the file at `from` under `key`, on the condition that the
    /// object is the generation `only`: 0 is that there is none.
    async fn put(
        &self,
        key: &ObjectKey,
        from: &Path,
        only: Option<i64>,
        meta: &Meta,
    ) -> Result<Answer> {
        let file = tokio::fs::File::open(from).await.map_err(io_at(from))?;
        let mut request = self.storage.write_object(&self.bucket, self.key(key), file);
        if let Some(cache_control) = meta.cache() {
            request = request.set_cache_control(cache_control);
        }
        if let Some(media_type) = meta.media() {
            request = request.set_content_type(media_type);
        }
        // each name is the object's own, and is answered as the header
        // `x-goog-meta-<name>`
        if !meta.metadata.is_empty() {
            request = request.set_metadata(&meta.metadata);
        }
        if let Some(generation) = only {
            request = request.set_if_generation_match(generation);
        }
        // the file is read as it is sent, and again from where a part of it
        // has to be sent again
        match request.send_unbuffered().await {
            Ok(_) => Ok(Answer::Other),
            // A write on no condition that is answered as if one had not
            // held was not done.
            Err(error)
                if only.is_none()
                    && matches!(answer(&error), Answer::Unmet | Answer::Unchanged) =>
            {
                Err(self.refused(key, &error))
            }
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
        let mut request = self.storage.read_object(&self.bucket, self.key(key));
        // a tag that is no generation is none this store gave: the
        // object is read
        if let Some(generation) = known.and_then(Tag::generation) {
            request = request.set_if_generation_not_match(generation);
        }
        if let Some(offset) = from {
            request = request.set_read_range(ReadRange::offset(offset));
        }
        let mut found = match request.send().await {
            Ok(found) => found,
            // The object ends before where the part was to begin: it is
            // there, and there is nothing of it to write.
            Err(error) if from.is_some() && error.http_status_code() == Some(416) => {
                return Ok(Got::Found(None));
            }
            Err(error) => {
                return match self.unread(key, error)? {
                    Answer::Unchanged => Ok(Got::Unchanged),
                    _ => Ok(Got::Missing),
                };
            }
        };
        let generation = found.object().generation;
        let at = self.at(key);
        let mut written = 0u64;
        while let Some(bytes) = found.next().await {
            let bytes = bytes.map_err(|error| read_failed(&at, written, &error))?;
            to.write_all(&bytes)
                .map_err(|error| not_taken(&at, written, error))?;
            written += bytes.len() as u64;
        }
        Ok(Got::Found(Some(Tag(generation.to_string()))))
    }
}

impl Source for GcsStore {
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
                .control
                .get_object()
                .set_bucket(&self.bucket)
                .set_object(self.key(key));
            match request.send().await {
                Ok(found) => Ok(u64::try_from(found.size).map_or(Size::Unknown, Size::Known)),
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(Size::Missing)
                }
            }
        })
    }

    fn media_type(&self, key: &ObjectKey) -> Result<Option<String>> {
        self.runtime.block_on(async {
            let request = self
                .control
                .get_object()
                .set_bucket(&self.bucket)
                .set_object(self.key(key));
            match request.send().await {
                Ok(found) => Ok(Some(found.content_type).filter(|said| !said.is_empty())),
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(None)
                }
            }
        })
    }

    fn metadata(&self, key: &ObjectKey) -> Result<Option<BTreeMap<String, String>>> {
        self.runtime.block_on(async {
            let request = self
                .control
                .get_object()
                .set_bucket(&self.bucket)
                .set_object(self.key(key));
            match request.send().await {
                Ok(found) => Ok(Some(found.metadata.into_iter().collect())),
                Err(error) => {
                    self.unread(key, error)?;
                    Ok(None)
                }
            }
        })
    }
}

impl Store for GcsStore {
    fn write(&self, key: &ObjectKey, from: &Path, meta: &Meta) -> Result<()> {
        meta.check()?;
        self.writable()?;
        self.runtime.block_on(async {
            match self.put(key, from, None, meta).await? {
                Answer::Missing => Err(Error::Io(io::Error::other(format!(
                    "gs://{}/{}: the bucket does not exist",
                    self.name,
                    self.key(key)
                )))),
                _ => Ok(()),
            }
        })
    }

    fn write_if(&self, key: &ObjectKey, from: &Path, when: &When, meta: &Meta) -> Result<Wrote> {
        meta.check()?;
        self.writable()?;
        let only = match when {
            When::Absent => 0,
            // A tag that is no generation is one the object is not, and
            // Cloud Storage is not asked: it reads 0 as there being no
            // object, and would write where there is none.
            When::Is(tag) => match tag.generation() {
                Some(generation) => generation,
                None => return Ok(Wrote::Conflict),
            },
        };
        self.runtime.block_on(async {
            let answer = self.put(key, from, Some(only), meta).await?;
            conditional(&self.at(key), answer)
        })
    }

    /// Cloud Storage makes the copy, by rewriting the object under the
    /// other key, with what is said of the object it is a copy of: its
    /// media type and its `Cache-Control`. A large object is rewritten over
    /// more than one request, and the copy is there when the last is done.
    fn copy(&self, from: &ObjectKey, to: &ObjectKey) -> Result<bool> {
        self.writable()?;
        if from == to {
            return Ok(self.size(from)? != Size::Missing);
        }
        self.runtime.block_on(async {
            let request = self
                .control
                .rewrite_object()
                .set_source_bucket(&self.bucket)
                .set_source_object(self.key(from))
                .set_destination_bucket(&self.bucket)
                .set_destination_name(self.key(to));
            match request.rewrite_until_done().await {
                Ok(_) => Ok(true),
                Err(error) => match answer(&error) {
                    // a copy is made on no condition
                    Answer::Unmet | Answer::Unchanged => Err(self.refused(from, &error)),
                    _ => {
                        self.failed(from, error)?;
                        Ok(false)
                    }
                },
            }
        })
    }

    fn delete(&self, key: &ObjectKey) -> Result<()> {
        self.writable()?;
        self.runtime.block_on(async {
            let request = self
                .control
                .delete_object()
                .set_bucket(&self.bucket)
                .set_object(self.key(key));
            match request.send().await {
                Ok(()) => Ok(()),
                Err(error) => match answer(&error) {
                    // An object is deleted on no condition: one that could
                    // not be was not, and is not taken for one that is gone.
                    Answer::Unmet | Answer::Unchanged => Err(self.refused(key, &error)),
                    _ => self.failed(key, error).map(|_| ()),
                },
            }
        })
    }

    fn list(&self, prefix: &Prefix) -> Result<Vec<Object>> {
        self.runtime.block_on(async {
            let mut objects = Vec::new();
            let mut pages = self
                .control
                .list_objects()
                .set_parent(&self.bucket)
                .set_prefix(self.key(prefix))
                .by_page();
            let mut first = true;
            while let Some(page) = pages.next().await {
                let page = match page {
                    Ok(page) => page,
                    Err(error) => {
                        page_failed(&self.at(prefix), self.anonymous, first, error)?;
                        return Ok(objects);
                    }
                };
                first = false;
                for object in page.objects {
                    // what the bucket has under a name that is no key is no
                    // object of the store
                    let Some(key) = object
                        .name
                        .strip_prefix(&self.prefix)
                        .and_then(|key| key.parse::<ObjectKey>().ok())
                    else {
                        continue;
                    };
                    let modified = object
                        .update_time
                        .and_then(|at| SystemTime::try_from(at).ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    objects.push(Object {
                        key,
                        size: u64::try_from(object.size).unwrap_or(0),
                        modified,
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
        Answer, answer, cannot_be_got, conditional, failed_at, page_failed, refuses_a_read,
    };
    use crate::Wrote;
    use google_cloud_auth::errors::CredentialsError;
    use google_cloud_gax::error::rpc::{Code, Status};

    /// What Cloud Storage answers with, as the client has it.
    fn answered(code: Code) -> google_cloud_storage::Error {
        google_cloud_storage::Error::service(Status::default().set_code(code))
    }

    /// A listing is whole or an error: a page after the first that fails is
    /// an error, whatever it failed with, and is not the end of the list.
    #[test]
    fn a_page_after_the_first_that_fails_is_an_error() {
        let at = "gs://bucket/a/";
        page_failed(at, false, true, answered(Code::NotFound)).unwrap();
        page_failed(at, true, true, answered(Code::PermissionDenied)).unwrap();
        let error = page_failed(at, false, true, answered(Code::PermissionDenied)).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        for (anonymous, code) in [
            (false, Code::NotFound),
            (true, Code::NotFound),
            (true, Code::PermissionDenied),
            (true, Code::FailedPrecondition),
            (false, Code::Unavailable),
        ] {
            let error = page_failed(at, anonymous, false, answered(code)).unwrap_err();
            assert_eq!(error.code(), "io", "{code:?}");
            assert!(error.to_string().contains(at), "{error}");
            assert!(error.to_string().contains("part of the listing"), "{error}");
        }
        let error = page_failed(at, false, false, answered(Code::PermissionDenied)).unwrap_err();
        assert_eq!(error.code(), "access-denied");
    }

    /// Where the condition is that there is no object, what is not found is
    /// the bucket: an error, and not a condition that did not hold.
    #[test]
    fn a_write_on_a_condition_to_a_bucket_that_is_gone_is_an_error() {
        let at = "gs://gone/a/one";
        // what is not found is the bucket, whatever the condition was: as
        // the client has it from a write, and from anything else
        for missing in [answer(&answered(Code::NotFound)), Answer::Missing] {
            assert_eq!(missing, Answer::Missing);
            let error = conditional(at, missing).unwrap_err();
            assert_eq!(error.code(), "io");
            assert!(error.to_string().contains(at), "{error}");
            assert!(
                error.to_string().contains("bucket does not exist"),
                "{error}"
            );
        }
        // the object's own: it is another generation, it is there, or it
        // has gone, and Cloud Storage says that the condition did not hold
        for unmet in [Code::FailedPrecondition, Code::Aborted, Code::AlreadyExists] {
            let unmet = answer(&answered(unmet));
            assert_eq!(unmet, Answer::Unmet);
            assert_eq!(conditional(at, unmet).unwrap(), Wrote::Conflict);
        }
        assert_eq!(conditional(at, Answer::Unchanged).unwrap(), Wrote::Conflict);
        assert_eq!(conditional(at, Answer::Other).unwrap(), Wrote::Written);
    }

    /// Credentials that stop being good while a store is used are said with
    /// why, and not with the address alone.
    #[test]
    fn credentials_that_fail_say_why() {
        let lost = CredentialsError::from_msg(false, "the token could not be renewed");
        let error = google_cloud_storage::Error::authentication(lost);
        let error = failed_at("gs://bucket/a/one", false, error).unwrap_err();
        assert_eq!(error.code(), "access-denied");
        let said = error.to_string();
        assert!(said.contains("gs://bucket/a/one"), "{said}");
        assert!(said.contains("the token could not be renewed"), "{said}");
        // what Cloud Storage denies is said as it was
        let error = failed_at("gs://bucket/a/one", false, answered(Code::PermissionDenied));
        assert_eq!(
            error.unwrap_err().to_string(),
            "access denied: gs://bucket/a/one"
        );
    }

    /// A metadata service that answers, and cannot give credentials now, is
    /// not a machine that has none.
    #[test]
    fn credentials_that_cannot_be_got_are_not_none() {
        // it has none: nothing answers, or what answers says there is no
        // account
        assert!(!cannot_be_got(None, false));
        for status in [400, 401, 403, 404, 405] {
            assert!(!cannot_be_got(Some(status), false), "{status}");
            assert!(!cannot_be_got(Some(status), true), "{status}");
        }
        // it has them, and they could not be got
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(cannot_be_got(Some(status), false), "{status}");
            assert!(cannot_be_got(Some(status), true), "{status}");
        }
        // a machine that names its metadata service has one
        assert!(cannot_be_got(None, true));
    }

    /// A read that Cloud Storage refuses as if a condition had not held is
    /// said to one with credentials, and is no object to one with none.
    #[test]
    fn a_read_that_is_refused_is_not_an_object_that_is_not_there() {
        assert!(refuses_a_read(Answer::Unmet, false));
        assert!(!refuses_a_read(Answer::Unmet, true));
        for answer in [
            Answer::Missing,
            Answer::Unchanged,
            Answer::Denied,
            Answer::Other,
        ] {
            assert!(!refuses_a_read(answer, false), "{answer:?}");
            assert!(!refuses_a_read(answer, true), "{answer:?}");
        }
    }
}
