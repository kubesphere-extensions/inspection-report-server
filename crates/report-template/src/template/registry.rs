//! The templates the server knows: built-in ones compiled into the binary
//! and platform templates read from `ReportTemplate` objects, with the
//! `ReportTemplateDefault` pointer to the platform default. A custom
//! template that fails to load keeps its last good version.
//!
//! Only the watch changes custom templates, in the order Kubernetes made
//! the changes. Template writes wait until the watch delivered them
//! instead of changing the registry themselves, so a write can never undo
//! a later change.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use arc_swap::{ArcSwap, ArcSwapOption};
use futures::StreamExt;
use kube::{
    Api, Client,
    api::ObjectMeta,
    runtime::{WatchStreamExt, watcher},
};
use report_document::TemplateRef;
use serde::Serialize;

use super::{
    BUILTIN_TEMPLATES, FALLBACK_TEMPLATE, ReportTemplate,
    crd::{
        self, BUILTIN_SCOPE, CREATED_BY, PLATFORM_DEFAULT, PLATFORM_SCOPE, ReportTemplateDefault,
        TemplateTarget, UPDATED_BY, platform_name,
    },
    is_builtin_name, parse,
};
use crate::{
    engine::Engine,
    error::{Error, Result, TemplateIssue},
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateEntry {
    pub name: String,
    pub builtin: bool,
    /// Resource version of the object, or the server version for built-ins.
    pub version: String,
    /// Who created the template and who last changed it, as Nexus named
    /// them; unknown for templates written without Nexus.
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    /// The template as last read, valid or not.
    #[serde(skip)]
    pub source: String,
    /// The last version that loaded, with its resource version.
    #[serde(skip)]
    pub loaded: Option<(Arc<ReportTemplate>, String)>,
    /// Why the last read failed.
    pub issues: Vec<TemplateIssue>,
    /// UID of the object.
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

/// A custom template as its object holds it.
#[derive(Debug, Clone, Default)]
pub struct CustomSource {
    pub name: String,
    /// The template; none when it could not be read.
    pub source: Option<String>,
    pub version: String,
    /// UID of the object, which identifies its deletion.
    pub uid: Option<String>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
}

impl CustomSource {
    /// The platform template an object holds; none for other scopes and for
    /// an object being deleted, which finalizers may keep for a while after
    /// the delete succeeded.
    pub fn from_object(object: &crd::ReportTemplate) -> Option<Self> {
        if object.metadata.deletion_timestamp.is_some() {
            return None;
        }
        let name = platform_name(object.metadata.name.as_deref()?)?;
        Some(Self {
            name: name.to_owned(),
            source: Some(object.spec.source.clone()),
            version: object.metadata.resource_version.clone().unwrap_or_default(),
            uid: object.metadata.uid.clone(),
            created_by: annotation(&object.metadata, CREATED_BY),
            updated_by: annotation(&object.metadata, UPDATED_BY),
        })
    }
}

fn annotation(meta: &ObjectMeta, key: &str) -> Option<String> {
    meta.annotations.as_ref()?.get(key).cloned()
}

/// The pointer to the platform default template, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultPointer {
    pub target: TemplateTarget,
    pub version: String,
    pub updated_by: Option<String>,
}

impl DefaultPointer {
    /// The pointer an object holds; none for one being deleted.
    pub fn from_object(object: &ReportTemplateDefault) -> Option<Self> {
        if object.metadata.deletion_timestamp.is_some() {
            return None;
        }
        Some(Self {
            target: object.spec.template.clone(),
            version: object.metadata.resource_version.clone().unwrap_or_default(),
            updated_by: annotation(&object.metadata, UPDATED_BY),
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
    /// The removal of a template the registry last had at `version`. A
    /// delete with that version as its precondition removes exactly it.
    Deleted { name: String, version: String },
    /// A version of the pointer to the platform default.
    Default { version: String },
}

/// How many recent changes writes can wait for.
const RECENT_CHANGES: usize = 1024;

pub struct Registry {
    engine: Arc<Engine>,
    max_bytes: usize,
    entries: ArcSwap<BTreeMap<String, TemplateEntry>>,
    /// The pointer to the platform default, if there is one.
    default: ArcSwapOption<DefaultPointer>,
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
            default: ArcSwapOption::empty(),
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
                    version: version.clone(),
                    created_by: None,
                    updated_by: None,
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
            tracing::warn!(template = %name, "a platform template takes the name of a built-in one and is ignored");
        }
        reserved
    }

    fn custom_entry(&self, item: CustomSource, previous: Option<&TemplateEntry>) -> TemplateEntry {
        let mut entry = TemplateEntry {
            name: item.name.clone(),
            builtin: false,
            version: item.version.clone(),
            created_by: item.created_by.clone(),
            updated_by: item.updated_by.clone(),
            source: item.source.clone().unwrap_or_default(),
            loaded: previous.and_then(|previous| previous.loaded.clone()),
            issues: Vec::new(),
            uid: item.uid.clone(),
        };
        let Some(source) = item.source else {
            entry.issues.push(TemplateIssue {
                path: String::new(),
                message: "the template cannot be read".to_owned(),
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
        let mut replaced = None;
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            let previous = entries.get(&item.name).filter(|entry| !entry.builtin);
            // A new object of the same name: the old one was deleted.
            replaced = previous
                .filter(|entry| !same_object(entry, &item))
                .map(deleted);
            let previous = previous.filter(|entry| same_object(entry, &item));
            let entry = self.custom_entry(item.clone(), previous);
            entries.insert(item.name.clone(), entry);
            entries
        });
        self.took_in(replaced.into_iter().chain([Change::Stored {
            name: item.name,
            version: item.version,
        }]));
    }

    /// The entry `item` would make, without storing it.
    pub fn entry_of(&self, item: CustomSource) -> TemplateEntry {
        self.custom_entry(item, None)
    }

    /// Removes a custom template whose object, with UID `uid`, was deleted.
    pub fn remove(&self, name: &str, uid: Option<&str>) {
        let mut removed = None;
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            removed = entries
                .get(name)
                .filter(|entry| {
                    !entry.builtin
                        && match (entry.uid.as_deref(), uid) {
                            (Some(current), Some(uid)) => current == uid,
                            _ => true,
                        }
                })
                .map(deleted);
            if removed.is_some() {
                entries.remove(name);
            }
            entries
        });
        self.took_in(removed);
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
            if self.took(change) {
                return true;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                _ => return false,
            }
        }
    }

    /// Whether the registry took in `change`. A template or pointer that is
    /// at the version is one, whether or not the record has aged out:
    /// writes that change nothing keep the version and bring no event.
    fn took(&self, change: &Change) -> bool {
        let current = match change {
            Change::Stored { name, version } => self
                .entries
                .load()
                .get(name)
                .is_some_and(|entry| !entry.builtin && entry.version == *version),
            Change::Default { version } => self
                .default
                .load()
                .as_ref()
                .is_some_and(|pointer| pointer.version == *version),
            Change::Deleted { .. } => false,
        };
        if current {
            return true;
        }
        self.recent
            .lock()
            .expect("recent changes lock")
            .contains(change)
    }

    /// Replaces every custom template, as a fresh watch lists them.
    pub fn replace(&self, items: Vec<CustomSource>) {
        let items: Vec<CustomSource> = items
            .into_iter()
            .filter(|item| !Self::is_builtin(&item.name))
            .collect();
        let listed: BTreeMap<&str, &CustomSource> = items
            .iter()
            .map(|item| (item.name.as_str(), item))
            .collect();
        let mut removed = Vec::new();
        self.entries.rcu(|entries| {
            // Gone from the list, or listed as a new object of the name.
            let previous = |entry: &TemplateEntry| {
                listed
                    .get(entry.name.as_str())
                    .is_some_and(|item| same_object(entry, item))
            };
            removed = entries
                .values()
                .filter(|entry| !entry.builtin && !previous(entry))
                .map(deleted)
                .collect();
            let mut next: BTreeMap<String, TemplateEntry> = entries
                .iter()
                .filter(|(_, entry)| entry.builtin)
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect();
            for item in &items {
                let previous = entries.get(&item.name).filter(|entry| previous(entry));
                next.insert(item.name.clone(), self.custom_entry(item.clone(), previous));
            }
            next
        });
        let stored = items.iter().map(|item| Change::Stored {
            name: item.name.clone(),
            version: item.version.clone(),
        });
        self.took_in(removed.into_iter().chain(stored));
    }

    /// Takes in the pointer to the platform default, or its removal.
    pub fn set_default(&self, pointer: Option<DefaultPointer>) {
        let change = pointer.as_ref().map(|pointer| Change::Default {
            version: pointer.version.clone(),
        });
        self.default.store(pointer.map(Arc::new));
        self.took_in(change);
    }

    /// The pointer to the platform default, as stored.
    pub fn default_pointer(&self) -> Option<DefaultPointer> {
        self.default.load().as_deref().cloned()
    }

    /// The platform default: the template the pointer names if it exists
    /// and loads, the built-in fallback otherwise.
    pub fn default_entry(&self) -> TemplateEntry {
        let entries = self.entries.load();
        let pointer = self.default.load();
        pointer
            .as_deref()
            .and_then(|pointer| {
                let TemplateTarget { scope, name } = &pointer.target;
                let entry = entries.get(name)?;
                match scope.as_str() {
                    BUILTIN_SCOPE => entry.builtin,
                    PLATFORM_SCOPE => !entry.builtin && entry.template().is_some(),
                    _ => false,
                }
                .then_some(entry)
            })
            .or_else(|| entries.get(FALLBACK_TEMPLATE))
            .cloned()
            .expect("the fallback template is built in")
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

/// Whether a custom entry and a listed template are one object, as far as
/// their UIDs tell.
fn same_object(entry: &TemplateEntry, item: &CustomSource) -> bool {
    match (&entry.uid, &item.uid) {
        (Some(entry), Some(item)) => entry == item,
        _ => true,
    }
}

/// The removal of `entry`.
fn deleted(entry: &TemplateEntry) -> Change {
    Change::Deleted {
        name: entry.name.clone(),
        version: entry.version.clone(),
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

/// What the watch of templates and of the default pointer delivers.
enum Watched {
    Template(watcher::Result<watcher::Event<crd::ReportTemplate>>),
    Default(watcher::Result<watcher::Event<ReportTemplateDefault>>),
}

/// Keeps the registry in step with the template objects of a namespace
/// and its pointer to the platform default. The registry is ready once
/// both are listed.
pub async fn watch(client: Client, namespace: String, registry: Arc<Registry>) {
    let templates = watcher(
        Api::<crd::ReportTemplate>::namespaced(client.clone(), &namespace),
        watcher::Config::default(),
    )
    .default_backoff()
    .map(Watched::Template);
    let defaults = watcher(
        Api::<ReportTemplateDefault>::namespaced(client, &namespace),
        watcher::Config::default().fields(&format!("metadata.name={PLATFORM_DEFAULT}")),
    )
    .default_backoff()
    .map(Watched::Default);
    let mut stream = futures::stream::select(templates.boxed(), defaults.boxed());
    let mut listed = Vec::new();
    let mut listed_default = None;
    let (mut templates_listed, mut default_listed) = (false, false);
    tracing::info!(%namespace, "watching report templates");
    while let Some(watched) = stream.next().await {
        match watched {
            Watched::Template(Ok(watcher::Event::Init)) => listed.clear(),
            Watched::Template(Ok(watcher::Event::InitApply(object))) => {
                listed.extend(CustomSource::from_object(&object));
            }
            Watched::Template(Ok(watcher::Event::InitDone)) => {
                registry.replace(std::mem::take(&mut listed));
                templates_listed = true;
            }
            Watched::Template(Ok(watcher::Event::Apply(object))) => {
                if let Some(item) = CustomSource::from_object(&object) {
                    registry.apply(item);
                } else if let Some(name) = object.metadata.name.as_deref().and_then(platform_name) {
                    // Being deleted: gone for reports already.
                    registry.remove(name, object.metadata.uid.as_deref());
                }
            }
            Watched::Template(Ok(watcher::Event::Delete(object))) => {
                if let Some(name) = object.metadata.name.as_deref().and_then(platform_name) {
                    registry.remove(name, object.metadata.uid.as_deref());
                }
            }
            Watched::Default(Ok(watcher::Event::Init)) => listed_default = None,
            Watched::Default(Ok(watcher::Event::InitApply(object))) => {
                listed_default = DefaultPointer::from_object(&object);
            }
            Watched::Default(Ok(watcher::Event::InitDone)) => {
                registry.set_default(listed_default.take());
                default_listed = true;
            }
            Watched::Default(Ok(watcher::Event::Apply(object))) => {
                registry.set_default(DefaultPointer::from_object(&object));
            }
            Watched::Default(Ok(watcher::Event::Delete(_))) => registry.set_default(None),
            Watched::Template(Err(error)) => {
                tracing::warn!(%error, "watching report templates failed; retrying")
            }
            Watched::Default(Err(error)) => {
                tracing::warn!(%error, "watching the default report template failed; retrying")
            }
        }
        if templates_listed && default_listed && !registry.is_ready() {
            registry.set_ready();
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

    fn custom(name: &str, source: Option<&str>, version: &str) -> CustomSource {
        CustomSource {
            name: name.into(),
            source: source.map(str::to_owned),
            version: version.into(),
            ..CustomSource::default()
        }
    }

    fn pointer(scope: &str, name: &str, version: &str) -> DefaultPointer {
        DefaultPointer {
            target: TemplateTarget {
                scope: scope.into(),
                name: name.into(),
            },
            version: version.into(),
            updated_by: None,
        }
    }

    const VALID: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: Custom\nblocks: []\n";

    #[test]
    fn loads_the_built_in_templates() {
        let registry = registry();
        assert!(registry.get("generic").unwrap().template().is_some());
        assert!(registry.get("customized").is_none());
        assert_eq!(registry.default_entry().name, "generic");
    }

    #[test]
    fn keeps_the_last_good_version() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        registry.set_default(Some(pointer(PLATFORM_SCOPE, "mine", "1")));
        assert_eq!(registry.default_entry().name, "mine");

        registry.apply(custom(
            "mine",
            Some("schemaVersion: 1\ntitle: [broken"),
            "2",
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
            custom("generic", Some(VALID), "1"),
            custom("empty", None, "1"),
        ]);
        assert!(registry.get("generic").unwrap().builtin);
        assert!(registry.get("empty").unwrap().template().is_none());
    }

    fn object(name: &str, version: &str, uid: &str) -> CustomSource {
        CustomSource {
            uid: Some(uid.into()),
            ..custom(name, Some(VALID), version)
        }
    }

    fn stored(name: &str, version: &str) -> Change {
        Change::Stored {
            name: name.into(),
            version: version.into(),
        }
    }

    fn deleted(name: &str, version: &str) -> Change {
        Change::Deleted {
            name: name.into(),
            version: version.into(),
        }
    }

    #[tokio::test]
    async fn waits_for_changes_the_watch_delivers() {
        let registry = Arc::new(registry());
        let wait = Duration::from_millis(50);
        assert!(!registry.wait_for(&stored("mine", "1"), wait).await);

        let watch = registry.clone();
        let delivery = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            watch.apply(object("mine", "1", "u1"));
        });
        assert!(
            registry
                .wait_for(&stored("mine", "1"), Duration::from_secs(5))
                .await
        );
        delivery.await.unwrap();

        // A removal is of the version the registry had: removing the
        // template at version 1 says nothing of a delete at version 2.
        registry.remove("mine", Some("u1"));
        registry.apply(object("mine", "2", "u1"));
        assert!(registry.wait_for(&deleted("mine", "1"), wait).await);
        assert!(!registry.wait_for(&deleted("mine", "2"), wait).await);
        registry.remove("mine", Some("u1"));
        assert!(registry.wait_for(&deleted("mine", "2"), wait).await);
        assert!(registry.get("mine").is_none());
    }

    #[tokio::test]
    async fn finds_writes_that_kept_the_version() {
        let registry = registry();
        registry.apply(object("mine", "1", "u1"));
        // Push the record out, as changes of other templates would.
        for version in 0..RECENT_CHANGES {
            registry.apply(object("other", &version.to_string(), "u2"));
        }
        assert!(
            !registry
                .recent
                .lock()
                .unwrap()
                .contains(&stored("mine", "1"))
        );
        // Saving it unchanged answers version 1 again, with no event.
        assert!(
            registry
                .wait_for(&stored("mine", "1"), Duration::ZERO)
                .await
        );
    }

    #[tokio::test]
    async fn tells_config_maps_of_one_name_apart() {
        let registry = registry();
        let wait = Duration::from_millis(50);
        registry.apply(object("mine", "1", "u1"));
        let broken = CustomSource {
            source: Some("schemaVersion: 1\ntitle: [broken".into()),
            ..object("mine", "3", "u2")
        };

        // Deleted and created again while the watch was away.
        registry.replace(vec![broken.clone()]);
        assert!(registry.wait_for(&deleted("mine", "1"), wait).await);
        let entry = registry.get("mine").unwrap();
        assert!(entry.template().is_none(), "keeps nothing of the old one");

        // The same, seen by the watch without the deletion.
        registry.apply(object("mine", "4", "u3"));
        assert!(registry.wait_for(&deleted("mine", "3"), wait).await);
        registry.apply(CustomSource {
            uid: Some("u4".into()),
            ..broken
        });
        assert!(registry.get("mine").unwrap().template().is_none());

        // A deletion of an older object leaves the current one alone.
        registry.remove("mine", Some("u3"));
        assert!(registry.get("mine").is_some());
    }

    #[test]
    fn reads_platform_templates_not_being_deleted() {
        let mut object = crd::ReportTemplate::new(
            "platform.mine",
            crd::ReportTemplateSpec {
                source: VALID.into(),
            },
        );
        object.metadata.annotations = Some(
            [(CREATED_BY.to_owned(), "alice".to_owned())]
                .into_iter()
                .collect(),
        );
        let item = CustomSource::from_object(&object).unwrap();
        assert_eq!(item.name, "mine");
        assert_eq!(item.created_by.as_deref(), Some("alice"));
        assert_eq!(item.updated_by, None);

        object.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
            ));
        assert!(CustomSource::from_object(&object).is_none());
        object.metadata.deletion_timestamp = None;
        for name in ["mine", "tenant.t.mine", "platform.Mine"] {
            object.metadata.name = Some(name.into());
            assert!(CustomSource::from_object(&object).is_none(), "{name}");
        }
    }

    #[test]
    fn follows_the_default_pointer() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        registry.apply(custom("broken", None, "1"));
        let cases = [
            (pointer(PLATFORM_SCOPE, "mine", "1"), "mine"),
            (pointer(BUILTIN_SCOPE, "generic", "2"), "generic"),
            // Gone, not loading, in the wrong scope or an unknown one.
            (pointer(PLATFORM_SCOPE, "missing", "3"), "generic"),
            (pointer(PLATFORM_SCOPE, "broken", "4"), "generic"),
            (pointer(BUILTIN_SCOPE, "mine", "5"), "generic"),
            (pointer(PLATFORM_SCOPE, "generic", "6"), "generic"),
            (pointer("tenant", "mine", "7"), "generic"),
        ];
        for (pointer, expected) in cases {
            registry.set_default(Some(pointer.clone()));
            assert_eq!(registry.default_entry().name, expected, "{pointer:?}");
        }
        registry.set_default(Some(pointer(PLATFORM_SCOPE, "mine", "8")));
        registry.remove("mine", None);
        assert_eq!(registry.default_entry().name, "generic");
        registry.apply(custom("mine", Some(VALID), "9"));
        assert_eq!(registry.default_entry().name, "mine");
        registry.set_default(None);
        assert_eq!(registry.default_entry().name, "generic");
        assert_eq!(registry.default_pointer(), None);
    }

    #[tokio::test]
    async fn waits_for_the_default_pointer() {
        let registry = registry();
        let wait = Duration::from_millis(50);
        let change = Change::Default {
            version: "1".into(),
        };
        assert!(!registry.wait_for(&change, wait).await);
        registry.set_default(Some(pointer(BUILTIN_SCOPE, "generic", "1")));
        assert!(registry.wait_for(&change, wait).await);
    }

    #[test]
    fn selects_templates() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        registry.apply(custom("broken", None, "1"));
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
