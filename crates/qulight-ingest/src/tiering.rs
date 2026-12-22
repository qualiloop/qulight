//! Store settings for retention, sealing and tiering, and the S3 glue for the span store.

use std::collections::BTreeMap;
use std::sync::Arc;

use qulight_catalog::Catalog;
use qulight_store::{Remote, StoreConfig};
use tokio::sync::Semaphore;

use crate::config::Config;
#[cfg(feature = "s3")]
use crate::log;

/// Applies the retention, sealing and tiering settings to the store's settings. Project
/// names in `project_retention_days` and `project_retention_max_bytes` are created in the
/// catalog when missing, so a project set up later still gets its retention.
///
/// # Errors
///
/// A message for a bad project name or S3 setting, or a binary built without S3.
pub(crate) fn configure(
    store: &mut StoreConfig,
    config: &Config,
    catalog: &Catalog,
    budget: &Arc<Semaphore>,
    budget_total: usize,
) -> Result<(), String> {
    store.retention_days = config.retention_days;
    let mut by_id = BTreeMap::new();
    for (name, days) in &config.project_retention_days {
        let p = catalog
            .ensure_project(name)
            .map_err(|e| format!("project_retention_days: {e}"))?;
        by_id.insert(p.id, *days);
    }
    store.project_retention_days = by_id;
    store.retention_max_bytes = config.retention_max_bytes;
    let mut by_id = BTreeMap::new();
    for (name, bytes) in &config.project_retention_max_bytes {
        let p = catalog
            .ensure_project(name)
            .map_err(|e| format!("project_retention_max_bytes: {e}"))?;
        by_id.insert(p.id, *bytes);
    }
    store.project_retention_max_bytes = by_id;
    store.seal_after = config.seal_after;
    store.seal_idle = config.seal_idle;
    store.seal_max_wait = config.seal_max_wait;
    // Sealing and uploads hold up to tens of MiB; wait while over a quarter of the request
    // budget is in use, so both peaks do not stack.
    let budget = Arc::clone(budget);
    store.may_work = Some(Arc::new(move || {
        budget.available_permits() >= budget_total - budget_total / 4
    }));
    if config.s3.enabled() {
        store.remote = Some(remote(config)?);
        store.tier_after_days = config.s3.tier_after_days;
    }
    Ok(())
}

#[cfg(not(feature = "s3"))]
fn remote(_config: &Config) -> Result<Arc<dyn Remote>, String> {
    Err(
        "s3_bucket is set but this binary was built without S3 support (cargo feature s3)"
            .to_owned(),
    )
}

#[cfg(feature = "s3")]
fn remote(config: &Config) -> Result<Arc<dyn Remote>, String> {
    let s3 = &config.s3;
    let endpoint = s3.endpoint_url();
    let client = qulight_s3::Client::new(qulight_s3::Config {
        endpoint: endpoint.clone(),
        bucket: s3.bucket.clone(),
        region: s3.region.clone(),
        path_style: s3.path_style,
        credentials: qulight_s3::Credentials::new(
            s3.access_key_id.clone(),
            s3.secret_access_key.0.clone(),
        ),
    })
    .map_err(|e| e.to_string())?;
    if endpoint.starts_with("http://") && !loopback_host(&endpoint) {
        log::warn(format_args!(
            "s3_endpoint {endpoint} is plain http: tiered data crosses the network unencrypted (the secret key is never sent)"
        ));
    }
    Ok(Arc::new(S3Remote {
        client,
        prefix: s3.prefix.clone(),
    }))
}

#[cfg(feature = "s3")]
fn loopback_host(url: &str) -> bool {
    let host = url
        .split_once("://")
        .map_or(url, |(_, r)| r)
        .rsplit_once(':')
        .map_or_else(|| url.split_once("://").map_or(url, |(_, r)| r), |(h, _)| h);
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(feature = "s3")]
struct S3Remote {
    client: qulight_s3::Client,
    prefix: String,
}

#[cfg(feature = "s3")]
fn err(e: &qulight_s3::Error) -> qulight_store::Error {
    qulight_store::Error::Remote(e.to_string())
}

#[cfg(feature = "s3")]
impl Remote for S3Remote {
    fn put_file(&self, key: &str, path: &std::path::Path) -> qulight_store::Result<u64> {
        self.client
            .put_file(&format!("{}{key}", self.prefix), path)
            .map(|p| p.size)
            .map_err(|e| err(&e))
    }

    fn size(&self, key: &str) -> qulight_store::Result<Option<u64>> {
        self.client
            .head(&format!("{}{key}", self.prefix))
            .map_err(|e| err(&e))
    }

    fn read(&self, key: &str, offset: u64, len: usize) -> qulight_store::Result<Vec<u8>> {
        self.client
            .get_range(&format!("{}{key}", self.prefix), offset, len)
            .map_err(|e| err(&e))
    }

    fn delete(&self, key: &str) -> qulight_store::Result<()> {
        self.client
            .delete(&format!("{}{key}", self.prefix))
            .map_err(|e| err(&e))
    }

    fn location(&self) -> String {
        format!("s3://{}/{}", self.client.bucket(), self.prefix)
    }
}

#[cfg(all(test, feature = "s3"))]
mod tests {
    use super::loopback_host;

    #[test]
    fn loopback_hosts() {
        assert!(loopback_host("http://127.0.0.1:9000"));
        assert!(loopback_host("http://localhost:9000"));
        assert!(loopback_host("http://[::1]:9000"));
        assert!(loopback_host("http://localhost"));
        assert!(!loopback_host("http://minio:9000"));
        assert!(!loopback_host("http://10.0.0.5"));
    }
}
