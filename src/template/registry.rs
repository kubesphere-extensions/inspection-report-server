//! The templates the server knows: built-in ones compiled into the binary
//! and custom ones read from labeled ConfigMaps. A custom template that
//! fails to load keeps its last good version.
//!
//! Only the watch changes custom templates, in the order Kubernetes made
//! the changes. Template writes wait until the watch delivered them
//! instead of changing the registry themselves, so a write can never undo
//! a later change.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use arc_swap::ArcSwap;
use futures::StreamExt;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Api, Client,
    runtime::{WatchStreamExt, watcher},
};
use serde::Serialize;

use super::{BUILTIN_TEMPLATES, FALLBACK_TEMPLATE, ReportTemplate, is_builtin_name, parse};
use crate::{
    document::TemplateRef,
    engine::Engine,
    error::{Error, Result, TemplateIssue},
};

/// Label that marks a ConfigMap as a report template.
pub const TEMPLATE_LABEL: &str = "inspection.nexus.kubesphere.io/report-template";
/// Label that marks the platform default template.
pub const DEFAULT_LABEL: &str = "inspection.nexus.kubesphere.io/default-template";
/// ConfigMap key that holds the template.
pub const TEMPLATE_KEY: &str = "template.yaml";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateEntry {
    pub name: String,
    pub builtin: bool,
    /// Whether the entry carries the default label.
    pub default_label: bool,
    /// ConfigMap resource version, or the server version for built-ins.
    pub version: String,
    /// The template as last read, valid or not.
    #[serde(skip)]
    pub source: String,
    /// The last version that loaded, with its resource version.
    #[serde(skip)]
    pub loaded: Option<(Arc<ReportTemplate>, String)>,
    /// Why the last read failed.
    pub issues: Vec<TemplateIssue>,
    /// UID of the ConfigMap.
    #[serde(skip)]
    pub uid: Option<String>,
}

impl TemplateEntry {
    pub fn template(&self) -> Option<&Arc<ReportTemplate>> {
        self.loaded.as_ref().map(|(template, _)| template)
    }

    pub fn reference(&self) -> TemplateRef {
        TemplateRef {
            name: self.name.clone(),
            builtin: self.builtin,
        }
    }

    /// Version of the template that renders, which stays the last one that
    /// loaded while a newer version fails.
    pub fn loaded_version(&self) -> Option<&str> {
        self.loaded.as_ref().map(|(_, version)| version.as_str())
    }
}

/// A custom template as a ConfigMap holds it.
#[derive(Debug, Clone)]
pub struct CustomSource {
    pub name: String,
    pub source: Option<String>,
    pub version: String,
    pub default_label: bool,
    /// UID of the ConfigMap, which identifies its deletion.
    pub uid: Option<String>,
}

impl CustomSource {
    /// The template a ConfigMap holds; none for a ConfigMap being deleted,
    /// which finalizers may keep for a while after the delete succeeded.
    pub fn from_config_map(config_map: &ConfigMap) -> Option<Self> {
        if config_map.metadata.deletion_timestamp.is_some() {
            return None;
        }
        let name = config_map.metadata.name.clone()?;
        let labels = config_map.metadata.labels.clone().unwrap_or_default();
        Some(Self {
            name,
            source: config_map
                .data
                .as_ref()
                .and_then(|data| data.get(TEMPLATE_KEY).cloned()),
            version: config_map
                .metadata
                .resource_version
                .clone()
                .unwrap_or_default(),
            default_label: labels
                .get(DEFAULT_LABEL)
                .is_some_and(|value| value == "true"),
            uid: config_map.metadata.uid.clone(),
        })
    }
}

/// The template a report renders with.
#[derive(Debug, Clone)]
pub struct Selection {
    pub template: Arc<ReportTemplate>,
    pub reference: TemplateRef,
}

/// A change of a custom template the registry took in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A version of a template; resource versions name one write.
    Stored { name: String, version: String },
    /// The deletion of the ConfigMap with this UID.
    Deleted { name: String, uid: String },
}

/// How many recent changes writes can wait for.
const RECENT_CHANGES: usize = 1024;

pub struct Registry {
    engine: Arc<Engine>,
    max_bytes: usize,
    entries: ArcSwap<BTreeMap<String, TemplateEntry>>,
    ready: AtomicBool,
    /// Recent changes, oldest first.
    recent: Mutex<VecDeque<Change>>,
    /// Counts changes, to wake writes that wait for one.
    changes: tokio::sync::watch::Sender<u64>,
}

impl Registry {
    /// A registry with the built-in templates, which must load.
    pub fn new(engine: Arc<Engine>, max_bytes: usize) -> Result<Self> {
        let registry = Self {
            engine,
            max_bytes,
            entries: ArcSwap::from_pointee(BTreeMap::new()),
            ready: AtomicBool::new(false),
            recent: Mutex::new(VecDeque::new()),
            changes: tokio::sync::watch::Sender::new(0),
        };
        let mut entries = BTreeMap::new();
        for (name, source) in BUILTIN_TEMPLATES {
            let template = registry.compile(source).map_err(|issues| {
                Error::internal(format!(
                    "built-in template {name} does not load: {issues:?}"
                ))
            })?;
            let version = format!("builtin-{}", env!("CARGO_PKG_VERSION"));
            entries.insert(
                name.to_owned(),
                TemplateEntry {
                    name: name.to_owned(),
                    builtin: true,
                    default_label: false,
                    version: version.clone(),
                    source: source.to_owned(),
                    loaded: Some((Arc::new(template), version)),
                    issues: Vec::new(),
                    uid: None,
                },
            );
        }
        registry.entries.store(Arc::new(entries));
        Ok(registry)
    }

    /// Parses and checks a template.
    pub fn compile(&self, source: &str) -> Result<ReportTemplate, Vec<TemplateIssue>> {
        let template = parse(source, self.max_bytes)?;
        let issues = self.engine.validate(&template);
        if issues.is_empty() {
            Ok(template)
        } else {
            Err(issues)
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    pub fn set_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    pub fn get(&self, name: &str) -> Option<TemplateEntry> {
        self.entries.load().get(name).cloned()
    }

    pub fn list(&self) -> Vec<TemplateEntry> {
        self.entries.load().values().cloned().collect()
    }

    fn is_builtin(name: &str) -> bool {
        let reserved = is_builtin_name(name);
        if reserved {
            tracing::warn!(template = %name, "a ConfigMap takes the name of a built-in template and is ignored");
        }
        reserved
    }

    fn custom_entry(&self, item: CustomSource, previous: Option<&TemplateEntry>) -> TemplateEntry {
        let mut entry = TemplateEntry {
            name: item.name.clone(),
            builtin: false,
            default_label: item.default_label,
            version: item.version.clone(),
            source: item.source.clone().unwrap_or_default(),
            loaded: previous.and_then(|previous| previous.loaded.clone()),
            issues: Vec::new(),
            uid: item.uid.clone(),
        };
        let Some(source) = item.source else {
            entry.issues.push(TemplateIssue {
                path: String::new(),
                message: format!("the ConfigMap has no {TEMPLATE_KEY}"),
            });
            return entry;
        };
        match self.compile(&source) {
            Ok(template) => entry.loaded = Some((Arc::new(template), item.version)),
            Err(issues) => {
                tracing::warn!(template = %item.name, ?issues, "report template does not load; keeping the last good version");
                entry.issues = issues;
            }
        }
        entry
    }

    /// Adds or updates a custom template.
    pub fn apply(&self, item: CustomSource) {
        if Self::is_builtin(&item.name) {
            return;
        }
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            let entry = self.custom_entry(item.clone(), entries.get(&item.name));
            entries.insert(item.name.clone(), entry);
            entries
        });
        self.took_in([Change::Stored {
            name: item.name,
            version: item.version,
        }]);
    }

    /// The entry `item` would make, without storing it.
    pub fn entry_of(&self, item: CustomSource) -> TemplateEntry {
        self.custom_entry(item, None)
    }

    /// Removes a custom template whose ConfigMap, with UID `uid`, was
    /// deleted.
    pub fn remove(&self, name: &str, uid: Option<&str>) {
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            if entries.get(name).is_some_and(|entry| !entry.builtin) {
                entries.remove(name);
            }
            entries
        });
        self.took_in(uid.map(|uid| Change::Deleted {
            name: name.to_owned(),
            uid: uid.to_owned(),
        }));
    }

    /// Records changes the registry took in and wakes the writes waiting.
    fn took_in(&self, changes: impl IntoIterator<Item = Change>) {
        let mut recent = self.recent.lock().expect("recent changes lock");
        for change in changes {
            if recent.len() == RECENT_CHANGES {
                recent.pop_front();
            }
            recent.push_back(change);
        }
        drop(recent);
        self.changes
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Waits until the registry took in `change`, for at most `timeout`.
    /// Everything the registry holds afterwards is at least as new.
    pub async fn wait_for(&self, change: &Change, timeout: Duration) -> bool {
        let mut changes = self.changes.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self
                .recent
                .lock()
                .expect("recent changes lock")
                .contains(change)
            {
                return true;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                _ => return false,
            }
        }
    }

    /// Replaces every custom template, as a fresh watch lists them.
    pub fn replace(&self, items: Vec<CustomSource>) {
        let items: Vec<CustomSource> = items
            .into_iter()
            .filter(|item| !Self::is_builtin(&item.name))
            .collect();
        let names: BTreeSet<String> = items.iter().map(|item| item.name.clone()).collect();
        let mut deleted = Vec::new();
        self.entries.rcu(|entries| {
            deleted = entries
                .values()
                .filter(|entry| !entry.builtin && !names.contains(&entry.name))
                .filter_map(|entry| {
                    Some(Change::Deleted {
                        name: entry.name.clone(),
                        uid: entry.uid.clone()?,
                    })
                })
                .collect();
            let mut next: BTreeMap<String, TemplateEntry> = entries
                .iter()
                .filter(|(name, entry)| entry.builtin || names.contains(*name))
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect();
            for item in &items {
                let entry = self.custom_entry(item.clone(), entries.get(&item.name));
                next.insert(item.name.clone(), entry);
            }
            next
        });
        let stored = items.into_iter().map(|item| Change::Stored {
            name: item.name,
            version: item.version,
        });
        self.took_in(deleted.into_iter().chain(stored));
    }

    /// The platform default: the first loadable custom template with the
    /// default label, the built-in fallback otherwise.
    pub fn default_entry(&self) -> TemplateEntry {
        let entries = self.entries.load();
        entries
            .values()
            .find(|entry| entry.default_label && entry.template().is_some())
            .or_else(|| entries.get(FALLBACK_TEMPLATE))
            .cloned()
            .expect("the fallback template is built in")
    }

    /// Templates with the default label, for reporting a conflict.
    pub fn default_labels(&self) -> Vec<String> {
        self.entries
            .load()
            .values()
            .filter(|entry| entry.default_label)
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// The template for a report: the one the request names, which must
    /// exist and load, or the platform default.
    pub fn select(&self, requested: Option<&str>) -> Result<Selection> {
        let Some(name) = requested else {
            return Ok(selection(self.default_entry()));
        };
        let entry = self
            .get(name)
            .filter(|entry| entry.template().is_some())
            .ok_or_else(|| Error::TemplateNotFound {
                name: name.to_owned(),
            })?;
        Ok(selection(entry))
    }
}

fn selection(entry: TemplateEntry) -> Selection {
    let template = entry
        .template()
        .cloned()
        .expect("selected templates are loaded");
    Selection {
        template,
        reference: entry.reference(),
    }
}

/// Keeps the registry in step with the labeled ConfigMaps of a namespace.
pub async fn watch(client: Client, namespace: String, registry: Arc<Registry>) {
    let api: Api<ConfigMap> = Api::namespaced(client, &namespace);
    let config = watcher::Config::default().labels(&format!("{TEMPLATE_LABEL}=true"));
    let mut stream = watcher(api, config).default_backoff().boxed();
    let mut listed = Vec::new();
    tracing::info!(%namespace, "watching report template ConfigMaps");
    while let Some(event) = stream.next().await {
        match event {
            Ok(watcher::Event::Init) => listed.clear(),
            Ok(watcher::Event::InitApply(config_map)) => {
                listed.extend(CustomSource::from_config_map(&config_map));
            }
            Ok(watcher::Event::InitDone) => {
                registry.replace(std::mem::take(&mut listed));
                registry.set_ready();
            }
            Ok(watcher::Event::Apply(config_map)) => {
                if let Some(item) = CustomSource::from_config_map(&config_map) {
                    registry.apply(item);
                } else if let Some(name) = config_map.metadata.name.as_deref() {
                    // Being deleted: gone for reports already.
                    registry.remove(name, config_map.metadata.uid.as_deref());
                }
            }
            Ok(watcher::Event::Delete(config_map)) => {
                if let Some(name) = config_map.metadata.name.as_deref() {
                    registry.remove(name, config_map.metadata.uid.as_deref());
                }
            }
            Err(error) => {
                tracing::warn!(%error, "watching report template ConfigMaps failed; retrying")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Limits;

    fn registry() -> Registry {
        Registry::new(Arc::new(Engine::new(Limits::default())), 1 << 20).unwrap()
    }

    fn custom(
        name: &str,
        source: Option<&str>,
        version: &str,
        default_label: bool,
    ) -> CustomSource {
        CustomSource {
            name: name.into(),
            source: source.map(str::to_owned),
            version: version.into(),
            default_label,
            uid: None,
        }
    }

    const VALID: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: Custom\nblocks: []\n";

    #[test]
    fn loads_the_built_in_templates() {
        let registry = registry();
        assert!(registry.get("generic").unwrap().template().is_some());
        assert!(registry.get("customized").unwrap().template().is_some());
        assert_eq!(registry.default_entry().name, "generic");
    }

    #[test]
    fn keeps_the_last_good_version() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1", true));
        assert_eq!(registry.default_entry().name, "mine");

        registry.apply(custom(
            "mine",
            Some("schemaVersion: 1\ntitle: [broken"),
            "2",
            true,
        ));
        let entry = registry.get("mine").unwrap();
        assert!(!entry.issues.is_empty());
        assert_eq!(entry.loaded_version(), Some("1"));
        assert_eq!(registry.default_entry().name, "mine");

        registry.remove("mine", None);
        assert!(registry.get("mine").is_none());
        assert_eq!(registry.default_entry().name, "generic");
    }

    #[test]
    fn refuses_built_in_names_and_missing_keys() {
        let registry = registry();
        registry.replace(vec![
            custom("generic", Some(VALID), "1", false),
            custom("empty", None, "1", false),
        ]);
        assert!(registry.get("generic").unwrap().builtin);
        assert!(registry.get("empty").unwrap().template().is_none());
    }

    #[tokio::test]
    async fn waits_for_changes_the_watch_delivers() {
        let registry = Arc::new(registry());
        let stored = |version: &str| Change::Stored {
            name: "mine".into(),
            version: version.into(),
        };
        let deleted = Change::Deleted {
            name: "mine".into(),
            uid: "u1".into(),
        };
        let wait = Duration::from_millis(50);
        assert!(!registry.wait_for(&stored("1"), wait).await);

        let watch = registry.clone();
        let delivery = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let mut item = custom("mine", Some(VALID), "1", false);
            item.uid = Some("u1".into());
            watch.apply(item);
        });
        assert!(
            registry
                .wait_for(&stored("1"), Duration::from_secs(5))
                .await
        );
        delivery.await.unwrap();
        assert!(!registry.wait_for(&deleted, wait).await);

        // A relist that no longer lists a template deleted it.
        registry.replace(vec![custom("other", Some(VALID), "2", false)]);
        assert!(registry.wait_for(&deleted, wait).await);
        assert!(
            registry
                .wait_for(
                    &Change::Stored {
                        name: "other".into(),
                        version: "2".into()
                    },
                    wait
                )
                .await
        );
        assert!(registry.get("mine").is_none());
    }

    #[test]
    fn skips_config_maps_being_deleted() {
        let mut config_map = ConfigMap::default();
        config_map.metadata.name = Some("mine".into());
        assert!(CustomSource::from_config_map(&config_map).is_some());
        config_map.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
            ));
        assert!(CustomSource::from_config_map(&config_map).is_none());
    }

    #[test]
    fn selects_templates() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1", false));
        registry.apply(custom("broken", None, "1", false));
        for name in ["missing", "broken"] {
            assert!(matches!(
                registry.select(Some(name)),
                Err(Error::TemplateNotFound { .. })
            ));
        }
        assert_eq!(
            registry.select(Some("mine")).unwrap().reference.name,
            "mine"
        );
        assert_eq!(registry.select(None).unwrap().reference.name, "generic");
    }
}
