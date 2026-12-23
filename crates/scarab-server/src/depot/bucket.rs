//! The bucket behind the Data Depot, for the Depot and for `depot verify`.

use scarab_storage::StorageError;
use scarab_storage_s3::S3Storage;

use crate::base::config::{Config, StoreConfig};

/// Open the object store `config` names. Asks it nothing.
pub(crate) fn open_bucket(config: &Config) -> Result<S3Storage, StorageError> {
    Ok(match &config.store {
        StoreConfig::S3(s3) => S3Storage::s3(
            s3.bucket.clone(),
            &s3.endpoint,
            &s3.region,
            s3.static_keys
                .as_ref()
                .map(|(a, s)| (a.as_str(), s.as_str())),
        )?,
        StoreConfig::LocalDir(dir) => S3Storage::local(dir)?,
    }
    .with_concurrency(config.cas_concurrency))
}
