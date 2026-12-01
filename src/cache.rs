//! Rendered reports of finished records. A record no longer changes once
//! it finishes, and the key holds the versions of the template and the
//! inspection task, so a change to either takes effect at once. Reports
//! with a cluster that failed to report are not cached.

use std::{num::NonZeroUsize, sync::Arc};

use lru::LruCache;
use tokio::sync::Mutex;

use crate::{document::ReportDocument, nexus::ScopeParams};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub scope: ScopeParams,
    pub task: String,
    /// The record's uid, so a record recreated under the same name misses.
    pub task_uid: String,
    pub template: String,
    pub template_version: String,
    /// The inspection task's `resourceVersion`, none without the task.
    pub plan_version: Option<String>,
    pub lang: String,
    pub timezone: String,
}

pub struct ReportCache {
    inner: Option<Mutex<LruCache<CacheKey, Arc<ReportDocument>>>>,
}

impl ReportCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: NonZeroUsize::new(capacity).map(|capacity| Mutex::new(LruCache::new(capacity))),
        }
    }

    pub async fn get(&self, key: &CacheKey) -> Option<Arc<ReportDocument>> {
        self.inner.as_ref()?.lock().await.get(key).cloned()
    }

    pub async fn put(&self, key: CacheKey, document: Arc<ReportDocument>) {
        if let Some(inner) = &self.inner {
            inner.lock().await.put(key, document);
        }
    }
}
