//! Objects in S3, Google Cloud Storage, Azure Blob Storage, over HTTPS and
//! on a filesystem, behind one interface.
//!
//! - A [`Store`] holds objects under keys, and is read and written. A
//!   [`Source`] is one that is only read.
//! - An [`ObjectKey`] is the key of an object, and a [`Prefix`] is what a
//!   listing is asked for.
//! - [`FsStore`] is a store in a directory and [`MemoryStore`] one in
//!   memory. They are always there. The rest are behind features, and
//!   nothing is compiled for a store that is not asked for: `HttpSource`
//!   with `https`, `S3Store` with `s3`, `GcsStore` with `gcs` and
//!   `AzureStore` with `azure`.
//! - [`open`] and [`open_source`] make the store a URL names, and [`locate`]
//!   says where it is without opening it.
//!
//! The rules are in `Design.md`.
//!
//! ```
//! use ostore::{Meta, ObjectKey, Source, Store};
//!
//! # fn main() -> ostore::Result<()> {
//! # let dir = std::env::temp_dir().join(format!("ostore-doc-{}", std::process::id()));
//! # std::fs::create_dir_all(&dir)?;
//! # let file = dir.join("hello.json");
//! # std::fs::write(&file, b"{}")?;
//! # let url = dir.join("store").display().to_string();
//! // `s3://bucket/path`, `gs://bucket/path`, `az://account/container/path`,
//! // `file:///srv/objects` or a path
//! let store = ostore::open(&url)?;
//! let key = ObjectKey::new("greetings/hello.json")?;
//! store.write(&key, &file, &Meta::of("application/json"))?;
//!
//! let mut contents = Vec::new();
//! assert!(store.read(&key, &mut contents)?);
//! assert_eq!(contents, b"{}");
//! # std::fs::remove_dir_all(&dir)?;
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "azure")]
mod azure;
mod error;
#[cfg(feature = "gcs")]
mod gcs;
#[cfg(feature = "https")]
mod https;
mod key;
mod location;
mod open;
#[cfg(feature = "s3")]
mod s3;
mod store;

#[cfg(feature = "azure")]
pub use azure::{AzureCredentials, AzureStore};
pub use error::{Error, Result};
#[cfg(feature = "gcs")]
pub use gcs::{GcsCredentials, GcsStore};
#[cfg(feature = "https")]
pub use https::{HttpAuth, HttpSource};
pub use key::{ObjectKey, Prefix};
pub use location::{Location, locate};
pub use open::{open, open_source};
#[cfg(feature = "s3")]
pub use s3::{S3Credentials, S3Store};
pub use store::{FsStore, Got, MemoryStore, Meta, Object, Size, Source, Store, Tag, When, Wrote};
