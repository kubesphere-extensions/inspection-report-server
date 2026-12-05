//! The templates the server knows: built-in ones compiled into the binary,
//! and platform and tenant templates read from `ReportTemplate` objects,
//! with the `ReportTemplateDefault` pointers to the platform's and each
//! tenant's default. A custom template that fails to load keeps its last
//! good version.
//!
//! Only the watch changes custom templates and pointers, in the order
//! Kubernetes made the changes. Writes wait until the watch delivered them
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

use arc_swap::ArcSwap;
use futures::StreamExt;
use kube::{
    Api, Client,
    api::ObjectMeta,
    runtime::{WatchStreamExt, watcher},
};
use report_document::{TemplateRef, TemplateScope};

use super::{
    BUILTIN_TEMPLATES, FALLBACK_TEMPLATE, ReportTemplate,
    crd::{self, CREATED_BY, ReportTemplateDefault, Scope, TemplateTarget, UPDATED_BY},
    is_builtin_name, parse,
};
use crate::{
    engine::Engine,
    error::{Error, Result, TemplateIssue},
};

/// A template by scope and name; names are unique only within a scope.
type Key = (Scope, String);

#[derive(Debug, Clone)]
pub struct TemplateEntry {
    pub scope: Scope,
    pub name: String,
    /// Resource version of the object, or the server version for built-ins.
    pub version: String,
    /// Who created the template and who last changed it, as Nexus named
    /// them; unknown for templates written without Nexus.
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    /// The template as last read, valid or not.
    pub source: String,
    /// The last version that loaded, with its resource version.
    pub loaded: Option<(Arc<ReportTemplate>, String)>,
    /// Why the last read failed.
    pub issues: Vec<TemplateIssue>,
    /// UID of the object.
    pub uid: Option<String>,
}

impl TemplateEntry {
    pub fn is_builtin(&self) -> bool {
        self.scope == Scope::Builtin
    }

    pub fn template(&self) -> Option<&Arc<ReportTemplate>> {
        self.loaded.as_ref().map(|(template, _)| template)
    }

    pub fn reference(&self) -> TemplateRef {
        TemplateRef {
            name: self.name.clone(),
            builtin: self.is_builtin(),
            scope: self.scope.kind(),
        }
    }

    /// Version of the template that renders, which stays the last one that
    /// loaded while a newer version fails.
    pub fn loaded_version(&self) -> Option<&str> {
        self.loaded.as_ref().map(|(_, version)| version.as_str())
    }

    fn key(&self) -> Key {
        (self.scope.clone(), self.name.clone())
    }
}

/// A custom template as its object holds it.
#[derive(Debug, Clone)]
pub struct CustomSource {
    /// The platform's or a tenant's.
    pub scope: Scope,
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
    /// A platform template with nothing but its name, source and version.
    pub fn platform(name: &str, source: Option<String>, version: &str) -> Self {
        Self {
            scope: Scope::Platform,
            name: name.to_owned(),
            source,
            version: version.to_owned(),
            uid: None,
            created_by: None,
            updated_by: None,
        }
    }

    /// The template an object holds; none for an object being deleted,
    /// which finalizers may keep for a while after the delete succeeded,
    /// and for names no template can have.
    pub fn from_object(object: &crd::ReportTemplate) -> Option<Self> {
        if object.metadata.deletion_timestamp.is_some() {
            return None;
        }
        let (scope, name) = Scope::of_object(object.metadata.name.as_deref()?)?;
        Some(Self {
            scope,
            name: name.to_owned(),
            source: Some(object.spec.source.clone()),
            version: object.metadata.resource_version.clone().unwrap_or_default(),
            uid: object.metadata.uid.clone(),
            created_by: annotation(&object.metadata, CREATED_BY),
            updated_by: annotation(&object.metadata, UPDATED_BY),
        })
    }

    fn key(&self) -> Key {
        (self.scope.clone(), self.name.clone())
    }
}

fn annotation(meta: &ObjectMeta, key: &str) -> Option<String> {
    meta.annotations.as_ref()?.get(key).cloned()
}

/// A pointer to the default template of the platform or a tenant, as
/// stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultPointer {
    /// Whose default it is.
    pub owner: Scope,
    pub target: TemplateTarget,
    pub version: String,
    pub updated_by: Option<String>,
    /// The object's UID, which tells a pointer deleted and created again
    /// apart from the one before.
    pub uid: Option<String>,
}

impl DefaultPointer {
    /// The pointer an object holds; none for one being deleted and for
    /// names no pointer can have.
    pub fn from_object(object: &ReportTemplateDefault) -> Option<Self> {
        if object.metadata.deletion_timestamp.is_some() {
            return None;
        }
        Some(Self {
            owner: Scope::of_default(object.metadata.name.as_deref()?)?,
            target: object.spec.template.clone(),
            version: object.metadata.resource_version.clone().unwrap_or_default(),
            updated_by: annotation(&object.metadata, UPDATED_BY),
            uid: object.metadata.uid.clone(),
        })
    }
}

/// The template a report renders with.
#[derive(Debug, Clone)]
pub struct Selection {
    pub template: Arc<ReportTemplate>,
    pub reference: TemplateRef,
}

/// A change the registry took in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A version of a template; resource versions name one write.
    Stored {
        scope: Scope,
        name: String,
        version: String,
    },
    /// The removal of a template the registry last had at `version`. A
    /// delete with that version as its precondition removes exactly it.
    Deleted {
        scope: Scope,
        name: String,
        version: String,
    },
    /// A version of the default pointer of `owner`.
    Default { owner: Scope, version: String },
    /// The removal of the default pointer of `owner`, last had at
    /// `version`.
    DefaultRemoved { owner: Scope, version: String },
}

/// How many recent changes writes can wait for.
const RECENT_CHANGES: usize = 1024;

pub struct Registry {
    engine: Arc<Engine>,
    max_bytes: usize,
    entries: ArcSwap<BTreeMap<Key, TemplateEntry>>,
    /// The default pointers, by owner.
    defaults: ArcSwap<BTreeMap<Scope, DefaultPointer>>,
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
            defaults: ArcSwap::from_pointee(BTreeMap::new()),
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
                (Scope::Builtin, name.to_owned()),
                TemplateEntry {
                    scope: Scope::Builtin,
                    name: name.to_owned(),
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

    pub fn get(&self, scope: &Scope, name: &str) -> Option<TemplateEntry> {
        self.entries
            .load()
            .get(&(scope.clone(), name.to_owned()))
            .cloned()
    }

    /// The templates seen from the route of `tenant`: the built-in and
    /// platform ones, and the tenant's own.
    pub fn list(&self, tenant: Option<&str>) -> Vec<TemplateEntry> {
        self.entries
            .load()
            .values()
            .filter(|entry| match &entry.scope {
                Scope::Builtin | Scope::Platform => true,
                Scope::Tenant(owner) => Some(owner.as_str()) == tenant,
            })
            .cloned()
            .collect()
    }

    /// How many custom templates `scope` has, loaded or not.
    pub fn count(&self, scope: &Scope) -> usize {
        self.entries
            .load()
            .keys()
            .filter(|(entry, _)| entry == scope)
            .count()
    }

    fn is_builtin(item: &CustomSource) -> bool {
        let reserved = is_builtin_name(&item.name);
        if reserved {
            tracing::warn!(template = %item.name, scope = ?item.scope, "a custom template takes the name of a built-in one and is ignored");
        }
        reserved || item.scope == Scope::Builtin
    }

    fn custom_entry(&self, item: CustomSource, previous: Option<&TemplateEntry>) -> TemplateEntry {
        let mut entry = TemplateEntry {
            scope: item.scope.clone(),
            name: item.name.clone(),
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
                tracing::warn!(template = %item.name, scope = ?item.scope, ?issues, "report template does not load; keeping the last good version");
                entry.issues = issues;
            }
        }
        entry
    }

    /// Adds or updates a custom template.
    pub fn apply(&self, item: CustomSource) {
        if Self::is_builtin(&item) {
            return;
        }
        let key = item.key();
        let mut replaced = None;
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            let previous = entries.get(&key);
            // A new object of the same name: the old one was deleted.
            replaced = previous
                .filter(|entry| !same_object(entry, &item))
                .map(deleted);
            let previous = previous.filter(|entry| same_object(entry, &item));
            let entry = self.custom_entry(item.clone(), previous);
            entries.insert(key.clone(), entry);
            entries
        });
        self.took_in(replaced.into_iter().chain([stored(&item)]));
    }

    /// The entry `item` would make, without storing it.
    pub fn entry_of(&self, item: CustomSource) -> TemplateEntry {
        self.custom_entry(item, None)
    }

    /// Removes a custom template whose object, with UID `uid`, was deleted.
    pub fn remove(&self, scope: &Scope, name: &str, uid: Option<&str>) {
        let key = (scope.clone(), name.to_owned());
        let mut removed = None;
        self.entries.rcu(|entries| {
            let mut entries = BTreeMap::clone(entries);
            removed = entries
                .get(&key)
                .filter(|entry| {
                    !entry.is_builtin()
                        && match (entry.uid.as_deref(), uid) {
                            (Some(current), Some(uid)) => current == uid,
                            _ => true,
                        }
                })
                .map(deleted);
            if removed.is_some() {
                entries.remove(&key);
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
            Change::Stored {
                scope,
                name,
                version,
            } => self
                .get(scope, name)
                .is_some_and(|entry| !entry.is_builtin() && entry.version == *version),
            Change::Default { owner, version } => self
                .defaults
                .load()
                .get(owner)
                .is_some_and(|pointer| pointer.version == *version),
            Change::Deleted { .. } | Change::DefaultRemoved { .. } => false,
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
            .filter(|item| !Self::is_builtin(item))
            .collect();
        let listed: BTreeMap<Key, &CustomSource> =
            items.iter().map(|item| (item.key(), item)).collect();
        let mut removed = Vec::new();
        self.entries.rcu(|entries| {
            // Gone from the list, or listed as a new object of the name.
            let previous = |entry: &TemplateEntry| {
                listed
                    .get(&entry.key())
                    .is_some_and(|item| same_object(entry, item))
            };
            removed = entries
                .values()
                .filter(|entry| !entry.is_builtin() && !previous(entry))
                .map(deleted)
                .collect();
            let mut next: BTreeMap<Key, TemplateEntry> = entries
                .iter()
                .filter(|(_, entry)| entry.is_builtin())
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect();
            for item in &items {
                let previous = entries.get(&item.key()).filter(|entry| previous(entry));
                next.insert(item.key(), self.custom_entry(item.clone(), previous));
            }
            next
        });
        self.took_in(removed.into_iter().chain(items.iter().map(stored)));
    }

    /// Takes in a default pointer. One that replaces another object of the
    /// same name, deleted while the watch was away, removes that one too.
    pub fn set_default(&self, pointer: DefaultPointer) {
        let mut changes = Vec::new();
        self.defaults.rcu(|defaults| {
            let mut defaults = BTreeMap::clone(defaults);
            let previous = defaults.insert(pointer.owner.clone(), pointer.clone());
            changes = previous
                .filter(|previous| !same_pointer(previous, &pointer))
                .map(|previous| removed_default(&previous))
                .into_iter()
                .chain([Change::Default {
                    owner: pointer.owner.clone(),
                    version: pointer.version.clone(),
                }])
                .collect();
            defaults
        });
        self.took_in(changes);
    }

    /// Takes in the removal of the default pointer of `owner` whose object
    /// has `uid`, if known; a newer object of the same name stays.
    pub fn remove_default(&self, owner: &Scope, uid: Option<&str>) {
        let mut change = None;
        self.defaults.rcu(|defaults| {
            let mut defaults = BTreeMap::clone(defaults);
            change = defaults
                .get(owner)
                .filter(|current| match (current.uid.as_deref(), uid) {
                    (Some(current), Some(uid)) => current == uid,
                    _ => true,
                })
                .map(removed_default);
            if change.is_some() {
                defaults.remove(owner);
            }
            defaults
        });
        self.took_in(change);
    }

    /// Replaces every default pointer, as a fresh watch lists them.
    pub fn replace_defaults(&self, pointers: Vec<DefaultPointer>) {
        let listed: BTreeMap<Scope, DefaultPointer> = pointers
            .into_iter()
            .map(|pointer| (pointer.owner.clone(), pointer))
            .collect();
        let previous = self.defaults.swap(Arc::new(listed.clone()));
        // Gone, or deleted and created again while the watch was away.
        let removed = previous
            .iter()
            .filter(|(owner, pointer)| {
                listed
                    .get(*owner)
                    .is_none_or(|listed| !same_pointer(pointer, listed))
            })
            .map(|(_, pointer)| removed_default(pointer));
        let stored = listed.iter().map(|(owner, pointer)| Change::Default {
            owner: owner.clone(),
            version: pointer.version.clone(),
        });
        self.took_in(removed.chain(stored).collect::<Vec<_>>());
    }

    /// The default pointer of `owner`, as stored.
    pub fn default_pointer(&self, owner: &Scope) -> Option<DefaultPointer> {
        self.defaults.load().get(owner).cloned()
    }

    /// The template `target` names, seen from the defaults of `owner`, if
    /// it exists and loads. Only a tenant's pointer names tenant templates,
    /// its own.
    fn target_entry(&self, target: &TemplateTarget, owner: &Scope) -> Option<TemplateEntry> {
        let kind = TemplateScope::parse(&target.scope)?;
        let scope = Scope::of(kind, owner.tenant())?;
        self.get(&scope, &target.name)
            .filter(|entry| entry.template().is_some())
    }

    /// The default seen from the route of `tenant`: the tenant's, then the
    /// platform's, then the built-in fallback. A pointer whose template is
    /// gone or does not load passes to the next.
    pub fn default_entry(&self, tenant: Option<&str>) -> TemplateEntry {
        let defaults = self.defaults.load();
        let owners = tenant
            .map(|tenant| Scope::Tenant(tenant.to_owned()))
            .into_iter()
            .chain([Scope::Platform]);
        owners
            .filter_map(|owner| {
                let pointer = defaults.get(&owner)?;
                self.target_entry(&pointer.target, &owner)
            })
            .next()
            .or_else(|| self.get(&Scope::Builtin, FALLBACK_TEMPLATE))
            .expect("the fallback template is built in")
    }

    /// The template for a report seen from the route of `tenant`: the one
    /// the request names, which must exist and load, or the default.
    pub fn select(
        &self,
        requested: Option<(TemplateScope, &str)>,
        tenant: Option<&str>,
    ) -> Result<Selection> {
        let Some((kind, name)) = requested else {
            return Ok(selection(self.default_entry(tenant)));
        };
        let scope = Scope::of(kind, tenant).ok_or_else(|| {
            Error::bad_request("tenant templates can be named only on tenant routes")
        })?;
        let entry = self
            .get(&scope, name)
            .filter(|entry| entry.template().is_some())
            .ok_or_else(|| Error::TemplateNotFound {
                name: name.to_owned(),
            })?;
        Ok(selection(entry))
    }
}

/// Whether two pointers of one owner are one object, as far as their UIDs
/// tell.
fn same_pointer(a: &DefaultPointer, b: &DefaultPointer) -> bool {
    match (a.uid.as_deref(), b.uid.as_deref()) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

fn removed_default(pointer: &DefaultPointer) -> Change {
    Change::DefaultRemoved {
        owner: pointer.owner.clone(),
        version: pointer.version.clone(),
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

fn stored(item: &CustomSource) -> Change {
    Change::Stored {
        scope: item.scope.clone(),
        name: item.name.clone(),
        version: item.version.clone(),
    }
}

/// The removal of `entry`.
fn deleted(entry: &TemplateEntry) -> Change {
    Change::Deleted {
        scope: entry.scope.clone(),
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

/// What the watch of templates and of the default pointers delivers.
enum Watched {
    Template(watcher::Result<watcher::Event<crd::ReportTemplate>>),
    Default(watcher::Result<watcher::Event<ReportTemplateDefault>>),
}

/// Takes in that the pointer `object` is gone or going.
fn remove_default_object(registry: &Registry, object: &ReportTemplateDefault) {
    if let Some(owner) = object.metadata.name.as_deref().and_then(Scope::of_default) {
        registry.remove_default(&owner, object.metadata.uid.as_deref());
    }
}

/// Keeps the registry in step with the template objects of a namespace
/// and its default pointers. The registry is ready once both are listed.
pub async fn watch(client: Client, namespace: String, registry: Arc<Registry>) {
    let templates = watcher(
        Api::<crd::ReportTemplate>::namespaced(client.clone(), &namespace),
        watcher::Config::default(),
    )
    .default_backoff()
    .map(Watched::Template);
    let defaults = watcher(
        Api::<ReportTemplateDefault>::namespaced(client, &namespace),
        watcher::Config::default(),
    )
    .default_backoff()
    .map(Watched::Default);
    let mut stream = futures::stream::select(templates.boxed(), defaults.boxed());
    let mut listed = Vec::new();
    let mut listed_defaults = Vec::new();
    let (mut templates_listed, mut defaults_listed) = (false, false);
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
                } else if let Some((scope, name)) =
                    object.metadata.name.as_deref().and_then(Scope::of_object)
                {
                    // Being deleted: gone for reports already.
                    registry.remove(&scope, name, object.metadata.uid.as_deref());
                }
            }
            Watched::Template(Ok(watcher::Event::Delete(object))) => {
                if let Some((scope, name)) =
                    object.metadata.name.as_deref().and_then(Scope::of_object)
                {
                    registry.remove(&scope, name, object.metadata.uid.as_deref());
                }
            }
            Watched::Default(Ok(watcher::Event::Init)) => listed_defaults.clear(),
            Watched::Default(Ok(watcher::Event::InitApply(object))) => {
                listed_defaults.extend(DefaultPointer::from_object(&object));
            }
            Watched::Default(Ok(watcher::Event::InitDone)) => {
                registry.replace_defaults(std::mem::take(&mut listed_defaults));
                defaults_listed = true;
            }
            Watched::Default(Ok(watcher::Event::Apply(object))) => {
                match DefaultPointer::from_object(&object) {
                    Some(pointer) => registry.set_default(pointer),
                    // Being deleted, or a name no pointer has.
                    None => remove_default_object(&registry, &object),
                }
            }
            Watched::Default(Ok(watcher::Event::Delete(object))) => {
                remove_default_object(&registry, &object);
            }
            Watched::Template(Err(error)) => {
                tracing::warn!(%error, "watching report templates failed; retrying")
            }
            Watched::Default(Err(error)) => {
                tracing::warn!(%error, "watching the default report templates failed; retrying")
            }
        }
        if templates_listed && defaults_listed && !registry.is_ready() {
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

    fn tenant(name: &str) -> Scope {
        Scope::Tenant(name.into())
    }

    fn custom(name: &str, source: Option<&str>, version: &str) -> CustomSource {
        CustomSource::platform(name, source.map(str::to_owned), version)
    }

    fn of_tenant(owner: &str, name: &str, source: Option<&str>, version: &str) -> CustomSource {
        CustomSource {
            scope: tenant(owner),
            ..custom(name, source, version)
        }
    }

    fn pointer(owner: Scope, scope: &str, name: &str, version: &str) -> DefaultPointer {
        DefaultPointer {
            owner,
            target: TemplateTarget {
                scope: scope.into(),
                name: name.into(),
            },
            version: version.into(),
            updated_by: None,
            uid: None,
        }
    }

    fn set(registry: &Registry, pointer: DefaultPointer) {
        registry.set_default(pointer);
    }

    const VALID: &str = "schemaVersion: 1\ndefaultLanguage: zh\ntitle: Custom\nblocks: []\n";

    #[test]
    fn loads_the_built_in_templates() {
        let registry = registry();
        let generic = registry.get(&Scope::Builtin, "generic").unwrap();
        assert!(generic.template().is_some());
        assert!(generic.is_builtin());
        assert_eq!(generic.reference().scope, TemplateScope::Builtin);
        assert!(registry.get(&Scope::Platform, "customized").is_none());
        assert_eq!(registry.default_entry(None).name, "generic");
    }

    #[test]
    fn keeps_the_last_good_version() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        set(&registry, pointer(Scope::Platform, "platform", "mine", "1"));
        assert_eq!(registry.default_entry(None).name, "mine");

        registry.apply(custom(
            "mine",
            Some("schemaVersion: 1\ntitle: [broken"),
            "2",
        ));
        let entry = registry.get(&Scope::Platform, "mine").unwrap();
        assert!(!entry.issues.is_empty());
        assert_eq!(entry.loaded_version(), Some("1"));
        assert_eq!(registry.default_entry(None).name, "mine");

        registry.remove(&Scope::Platform, "mine", None);
        assert!(registry.get(&Scope::Platform, "mine").is_none());
        assert_eq!(registry.default_entry(None).name, "generic");
    }

    #[test]
    fn refuses_built_in_names_and_missing_keys() {
        let registry = registry();
        registry.replace(vec![
            custom("generic", Some(VALID), "1"),
            of_tenant("t1", "generic", Some(VALID), "1"),
            custom("empty", None, "1"),
        ]);
        assert!(registry.get(&Scope::Platform, "generic").is_none());
        assert!(registry.get(&tenant("t1"), "generic").is_none());
        assert!(
            registry
                .get(&Scope::Platform, "empty")
                .unwrap()
                .template()
                .is_none()
        );
    }

    #[test]
    fn keeps_tenants_apart() {
        let registry = registry();
        registry.replace(vec![
            custom("shared", Some(VALID), "1"),
            of_tenant("t1", "mine", Some(VALID), "1"),
            of_tenant("t1", "shared", Some(VALID), "1"),
            of_tenant("t2", "mine", Some(VALID), "1"),
        ]);
        let names = |tenant: Option<&str>| {
            registry
                .list(tenant)
                .into_iter()
                .filter(|entry| !entry.is_builtin())
                .map(|entry| (entry.scope.kind(), entry.name))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(None), [(TemplateScope::Platform, "shared".into())]);
        assert_eq!(
            names(Some("t1")),
            [
                (TemplateScope::Platform, "shared".into()),
                (TemplateScope::Tenant, "mine".into()),
                (TemplateScope::Tenant, "shared".into()),
            ]
        );
        assert_eq!(registry.count(&tenant("t1")), 2);
        assert_eq!(registry.count(&tenant("t3")), 0);

        registry.remove(&tenant("t1"), "mine", None);
        assert!(registry.get(&tenant("t1"), "mine").is_none());
        assert!(registry.get(&tenant("t2"), "mine").is_some());
    }

    fn object(name: &str, version: &str, uid: &str) -> CustomSource {
        CustomSource {
            uid: Some(uid.into()),
            ..custom(name, Some(VALID), version)
        }
    }

    fn stored(name: &str, version: &str) -> Change {
        Change::Stored {
            scope: Scope::Platform,
            name: name.into(),
            version: version.into(),
        }
    }

    fn deleted(name: &str, version: &str) -> Change {
        Change::Deleted {
            scope: Scope::Platform,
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
        registry.remove(&Scope::Platform, "mine", Some("u1"));
        registry.apply(object("mine", "2", "u1"));
        assert!(registry.wait_for(&deleted("mine", "1"), wait).await);
        assert!(!registry.wait_for(&deleted("mine", "2"), wait).await);
        registry.remove(&Scope::Platform, "mine", Some("u1"));
        assert!(registry.wait_for(&deleted("mine", "2"), wait).await);
        assert!(registry.get(&Scope::Platform, "mine").is_none());

        // Changes are of one scope.
        registry.apply(of_tenant("t1", "mine", Some(VALID), "3"));
        assert!(!registry.wait_for(&stored("mine", "3"), wait).await);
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
    async fn tells_objects_of_one_name_apart() {
        let registry = registry();
        let wait = Duration::from_millis(50);
        registry.apply(object("mine", "1", "u1"));
        let broken = CustomSource {
            source: Some("schemaVersion: 1\ntitle: [broken".into()),
            ..object("mine", "3", "u2")
        };
        let get = || registry.get(&Scope::Platform, "mine");

        // Deleted and created again while the watch was away.
        registry.replace(vec![broken.clone()]);
        assert!(registry.wait_for(&deleted("mine", "1"), wait).await);
        assert!(
            get().unwrap().template().is_none(),
            "keeps nothing of the old one"
        );

        // The same, seen by the watch without the deletion.
        registry.apply(object("mine", "4", "u3"));
        assert!(registry.wait_for(&deleted("mine", "3"), wait).await);
        registry.apply(CustomSource {
            uid: Some("u4".into()),
            ..broken
        });
        assert!(get().unwrap().template().is_none());

        // A deletion of an older object leaves the current one alone.
        registry.remove(&Scope::Platform, "mine", Some("u3"));
        assert!(get().is_some());
    }

    #[test]
    fn reads_templates_not_being_deleted() {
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
        assert_eq!(
            (&item.scope, item.name.as_str()),
            (&Scope::Platform, "mine")
        );
        assert_eq!(item.created_by.as_deref(), Some("alice"));
        assert_eq!(item.updated_by, None);

        object.metadata.name = Some("tenant.t.mine".into());
        let item = CustomSource::from_object(&object).unwrap();
        assert_eq!((&item.scope, item.name.as_str()), (&tenant("t"), "mine"));

        object.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
            ));
        assert!(CustomSource::from_object(&object).is_none());
        object.metadata.deletion_timestamp = None;
        for name in ["mine", "tenant.mine", "platform.Mine"] {
            object.metadata.name = Some(name.into());
            assert!(CustomSource::from_object(&object).is_none(), "{name}");
        }
    }

    #[test]
    fn reads_default_pointers_by_name() {
        let mut object = ReportTemplateDefault::new(
            "tenant.t1",
            crd::ReportTemplateDefaultSpec {
                template: TemplateTarget {
                    scope: "tenant".into(),
                    name: "mine".into(),
                },
            },
        );
        assert_eq!(
            DefaultPointer::from_object(&object).unwrap().owner,
            tenant("t1")
        );
        object.metadata.name = Some("other".into());
        assert!(DefaultPointer::from_object(&object).is_none());
    }

    #[test]
    fn follows_the_platform_default() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        registry.apply(custom("broken", None, "1"));
        let at =
            |scope: &str, name: &str, version: &str| pointer(Scope::Platform, scope, name, version);
        let cases = [
            (at("platform", "mine", "1"), "mine"),
            (at("builtin", "generic", "2"), "generic"),
            // Gone, not loading, in the wrong scope or an unknown one.
            (at("platform", "missing", "3"), "generic"),
            (at("platform", "broken", "4"), "generic"),
            (at("builtin", "mine", "5"), "generic"),
            (at("platform", "generic", "6"), "generic"),
            (at("tenant", "mine", "7"), "generic"),
            (at("other", "mine", "8"), "generic"),
        ];
        for (pointer, expected) in cases {
            set(&registry, pointer.clone());
            assert_eq!(registry.default_entry(None).name, expected, "{pointer:?}");
        }
        set(&registry, at("platform", "mine", "9"));
        registry.remove(&Scope::Platform, "mine", None);
        assert_eq!(registry.default_entry(None).name, "generic");
        registry.apply(custom("mine", Some(VALID), "10"));
        assert_eq!(registry.default_entry(None).name, "mine");
        registry.remove_default(&Scope::Platform, None);
        assert_eq!(registry.default_entry(None).name, "generic");
        assert_eq!(registry.default_pointer(&Scope::Platform), None);
    }

    #[test]
    fn falls_back_from_the_tenant_default() {
        let registry = registry();
        registry.replace(vec![
            custom("shared", Some(VALID), "1"),
            of_tenant("t1", "mine", Some(VALID), "1"),
            of_tenant("t2", "theirs", Some(VALID), "1"),
        ]);
        let default = |tenant: Option<&str>| {
            let entry = registry.default_entry(tenant);
            (entry.scope.kind(), entry.name)
        };
        let t1 = || tenant("t1");
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Builtin, "generic".into())
        );

        set(
            &registry,
            pointer(Scope::Platform, "platform", "shared", "1"),
        );
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Platform, "shared".into())
        );

        set(&registry, pointer(t1(), "tenant", "mine", "2"));
        assert_eq!(default(Some("t1")), (TemplateScope::Tenant, "mine".into()));
        // Other tenants and the platform keep theirs.
        assert_eq!(
            default(Some("t2")),
            (TemplateScope::Platform, "shared".into())
        );
        assert_eq!(default(None), (TemplateScope::Platform, "shared".into()));

        // A tenant default names only the tenant's own templates.
        set(&registry, pointer(t1(), "tenant", "theirs", "3"));
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Platform, "shared".into())
        );
        set(&registry, pointer(t1(), "builtin", "generic", "4"));
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Builtin, "generic".into())
        );

        set(&registry, pointer(t1(), "tenant", "mine", "5"));
        registry.remove(&t1(), "mine", None);
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Platform, "shared".into())
        );
        registry.remove_default(&Scope::Platform, None);
        assert_eq!(
            default(Some("t1")),
            (TemplateScope::Builtin, "generic".into())
        );
    }

    #[tokio::test]
    async fn waits_for_default_pointers() {
        let registry = registry();
        let wait = Duration::from_millis(50);
        let change = |owner: Scope, version: &str| Change::Default {
            owner,
            version: version.into(),
        };
        assert!(!registry.wait_for(&change(Scope::Platform, "1"), wait).await);
        set(
            &registry,
            pointer(Scope::Platform, "builtin", "generic", "1"),
        );
        assert!(registry.wait_for(&change(Scope::Platform, "1"), wait).await);
        assert!(!registry.wait_for(&change(tenant("t1"), "1"), wait).await);

        let removed = Change::DefaultRemoved {
            owner: Scope::Platform,
            version: "1".into(),
        };
        registry.replace_defaults(vec![pointer(tenant("t1"), "builtin", "generic", "2")]);
        assert!(registry.wait_for(&removed, wait).await);
        assert!(registry.wait_for(&change(tenant("t1"), "2"), wait).await);
    }

    #[tokio::test]
    async fn tells_pointers_of_one_name_apart() {
        let registry = registry();
        let wait = Duration::from_millis(50);
        let with_uid = |version: &str, uid: &str| DefaultPointer {
            uid: Some(uid.into()),
            ..pointer(Scope::Platform, "builtin", "generic", version)
        };
        let removed = |version: &str| Change::DefaultRemoved {
            owner: Scope::Platform,
            version: version.into(),
        };
        set(&registry, with_uid("1", "u1"));

        // Deleted and created again while the watch was away.
        registry.replace_defaults(vec![with_uid("2", "u2")]);
        assert!(registry.wait_for(&removed("1"), wait).await);

        // The same, seen by the watch without the deletion.
        set(&registry, with_uid("3", "u3"));
        assert!(registry.wait_for(&removed("2"), wait).await);
        // Changes of one object remove nothing.
        set(&registry, with_uid("4", "u3"));
        assert!(!registry.wait_for(&removed("3"), wait).await);

        // A deletion of an older object leaves the current one alone.
        registry.remove_default(&Scope::Platform, Some("u2"));
        assert!(registry.default_pointer(&Scope::Platform).is_some());
        registry.remove_default(&Scope::Platform, Some("u3"));
        assert!(registry.wait_for(&removed("4"), wait).await);
        assert_eq!(registry.default_pointer(&Scope::Platform), None);
    }

    #[test]
    fn selects_templates() {
        let registry = registry();
        registry.apply(custom("mine", Some(VALID), "1"));
        registry.apply(custom("broken", None, "1"));
        registry.apply(of_tenant("t1", "own", Some(VALID), "1"));
        let platform = TemplateScope::Platform;
        for name in ["missing", "broken", "generic"] {
            assert!(matches!(
                registry.select(Some((platform, name)), None),
                Err(Error::TemplateNotFound { .. })
            ));
        }
        let reference = registry
            .select(Some((platform, "mine")), None)
            .unwrap()
            .reference;
        assert_eq!(
            (reference.scope, reference.name.as_str()),
            (platform, "mine")
        );
        let reference = registry.select(None, None).unwrap().reference;
        assert_eq!(
            (reference.scope, reference.builtin),
            (TemplateScope::Builtin, true)
        );

        let own = Some((TemplateScope::Tenant, "own"));
        assert_eq!(
            registry.select(own, Some("t1")).unwrap().reference.scope,
            TemplateScope::Tenant
        );
        assert!(matches!(
            registry.select(own, Some("t2")),
            Err(Error::TemplateNotFound { .. })
        ));
        assert!(matches!(
            registry.select(own, None),
            Err(Error::BadRequest { .. })
        ));
    }
}
