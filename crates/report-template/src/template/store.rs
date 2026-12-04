//! Where custom templates are written: labeled ConfigMaps in the namespace
//! the registry watches. The server writes them with its own service
//! account; Nexus decides who may call the write endpoints.

use std::collections::BTreeMap;

use futures::future::BoxFuture;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Api, Client,
    api::{DeleteParams, ListParams, ObjectMeta, Patch, PatchParams, PostParams, Preconditions},
};
use serde_json::json;

use super::registry::{CustomSource, DEFAULT_LABEL, TEMPLATE_KEY, TEMPLATE_LABEL};
use crate::error::{Error, Result};

/// Writes custom templates. Each call returns once the write is stored,
/// with what identifies it in the registry's watch.
pub trait TemplateStore: Send + Sync {
    /// Stores a new template; fails with [`Error::TemplateExists`] when the
    /// name is taken, by a template or anything else.
    fn create(&self, name: String, source: String) -> BoxFuture<'_, Result<CustomSource>>;

    /// Replaces the source of a template and keeps its labels. With
    /// `version`, fails with [`Error::TemplateConflict`] unless the stored
    /// template still has that version.
    fn update(
        &self,
        name: String,
        source: String,
        version: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>>;

    /// Deletes a template and returns the version it deleted: the delete
    /// fails unless the template is still at that version.
    fn delete(&self, name: String) -> BoxFuture<'_, Result<String>>;

    /// Makes `name` the only template with the default label; with none,
    /// takes the label off every template, which leaves the built-in
    /// fallback as the default. Returns the templates whose labels changed,
    /// as stored. Fails with [`Error::TemplateNotFound`] when `name` is no
    /// template.
    fn set_default(&self, name: Option<String>) -> BoxFuture<'_, Result<Vec<CustomSource>>>;
}

/// Templates as labeled ConfigMaps of one namespace.
pub struct ConfigMapStore {
    api: Api<ConfigMap>,
    /// Serializes default changes, which touch several ConfigMaps: two at
    /// once could each take the label off the other's template.
    default_lock: tokio::sync::Mutex<()>,
}

impl ConfigMapStore {
    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
            default_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// The ConfigMap of a template. ConfigMaps without the template label
    /// are not templates, and the API must not change them.
    async fn get(&self, name: &str) -> Result<ConfigMap> {
        // Anything else is no ConfigMap name, and must not reach the
        // request path.
        if !is_valid_name(name) {
            return Err(Error::TemplateNotFound {
                name: name.to_owned(),
            });
        }
        let config_map = self
            .api
            .get_opt(name)
            .await
            .map_err(|error| kube_error(name, error))?;
        config_map
            .filter(|config_map| {
                is_template(config_map) && config_map.metadata.deletion_timestamp.is_none()
            })
            .ok_or_else(|| Error::TemplateNotFound {
                name: name.to_owned(),
            })
    }
}

fn is_template(config_map: &ConfigMap) -> bool {
    config_map
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(TEMPLATE_LABEL))
        .is_some_and(|value| value == "true")
}

fn is_default(config_map: &ConfigMap) -> bool {
    config_map
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(DEFAULT_LABEL))
        .is_some_and(|value| value == "true")
}

fn stored(name: &str, config_map: &ConfigMap) -> Result<CustomSource> {
    CustomSource::from_config_map(config_map).ok_or_else(|| {
        Error::internal(format!(
            "the ConfigMap of template {name} has no name or is being deleted"
        ))
    })
}

/// Errors of the Kubernetes API in the terms of the template API.
fn kube_error(name: &str, error: kube::Error) -> Error {
    let name = name.to_owned();
    match error {
        kube::Error::Api(status) if status.is_already_exists() => Error::TemplateExists { name },
        kube::Error::Api(status) if status.is_not_found() => Error::TemplateNotFound { name },
        kube::Error::Api(status) if status.is_conflict() => Error::TemplateConflict { name },
        error => Error::internal(format!("cannot write report template {name}: {error}")),
    }
}

impl TemplateStore for ConfigMapStore {
    fn create(&self, name: String, source: String) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let config_map = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(name.clone()),
                    labels: Some(BTreeMap::from([(
                        TEMPLATE_LABEL.to_owned(),
                        "true".to_owned(),
                    )])),
                    ..ObjectMeta::default()
                },
                data: Some(BTreeMap::from([(TEMPLATE_KEY.to_owned(), source)])),
                ..ConfigMap::default()
            };
            let created = self
                .api
                .create(&PostParams::default(), &config_map)
                .await
                .map_err(|error| kube_error(&name, error))?;
            stored(&name, &created)
        })
    }

    fn update(
        &self,
        name: String,
        source: String,
        version: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let mut config_map = self.get(&name).await?;
            // Replace exactly what was read: an empty resource version would
            // make the replace unconditional, so compare here and keep the
            // one read.
            if version.is_some_and(|version| {
                config_map.metadata.resource_version.as_ref() != Some(&version)
            }) {
                return Err(Error::TemplateConflict { name });
            }
            config_map
                .data
                .get_or_insert_default()
                .insert(TEMPLATE_KEY.to_owned(), source);
            // The resource version makes the replace fail if the ConfigMap
            // changed since it was read, so a label removed meanwhile is
            // never written back.
            let replaced = self
                .api
                .replace(&name, &PostParams::default(), &config_map)
                .await
                .map_err(|error| kube_error(&name, error))?;
            stored(&name, &replaced)
        })
    }

    fn delete(&self, name: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let config_map = self.get(&name).await?;
            // Delete the ConfigMap checked above, not one relabeled or
            // recreated since.
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    resource_version: config_map.metadata.resource_version.clone(),
                    uid: config_map.metadata.uid.clone(),
                }),
                ..DeleteParams::default()
            };
            self.api
                .delete(&name, &params)
                .await
                .map_err(|error| kube_error(&name, error))?;
            Ok(config_map.metadata.resource_version.unwrap_or_default())
        })
    }

    fn set_default(&self, name: Option<String>) -> BoxFuture<'_, Result<Vec<CustomSource>>> {
        Box::pin(async move {
            let _serialized = self.default_lock.lock().await;
            let mut changed = Vec::new();
            // Label the new default before unlabeling the old ones, so a
            // failure halfway leaves it labeled and a retry finishes.
            if let Some(name) = &name {
                let config_map = self.get(name).await?;
                if !is_default(&config_map) {
                    // The resource version makes the patch fail if the
                    // ConfigMap changed since it was checked to be a
                    // template.
                    let patch = json!({
                        "metadata": {
                            "resourceVersion": config_map.metadata.resource_version,
                            "labels": { DEFAULT_LABEL: "true" },
                        }
                    });
                    let patched = self
                        .api
                        .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                        .await
                        .map_err(|error| kube_error(name, error))?;
                    changed.push(stored(name, &patched)?);
                }
            }
            let selector = format!("{TEMPLATE_LABEL}=true,{DEFAULT_LABEL}=true");
            let labeled = self
                .api
                .list(&ListParams::default().labels(&selector))
                .await
                .map_err(|error| {
                    Error::internal(format!("cannot list default report templates: {error}"))
                })?;
            // Removing the label changes nothing else, so it needs no
            // precondition.
            let unlabel = json!({ "metadata": { "labels": { DEFAULT_LABEL: null } } });
            for config_map in labeled.items {
                let Some(other) = config_map.metadata.name else {
                    continue;
                };
                if name.as_ref() == Some(&other) {
                    continue;
                }
                match self
                    .api
                    .patch(&other, &PatchParams::default(), &Patch::Merge(&unlabel))
                    .await
                {
                    // The watch reports only what is still a template.
                    Ok(patched) if is_template(&patched) => {
                        changed.extend(CustomSource::from_config_map(&patched));
                    }
                    Ok(_) => {}
                    // Deleted meanwhile: no default any more either.
                    Err(kube::Error::Api(status)) if status.is_not_found() => {}
                    Err(error) => return Err(kube_error(&other, error)),
                }
            }
            Ok(changed)
        })
    }
}

/// Whether `name` can name a ConfigMap: a DNS subdomain (RFC 1123) of
/// lowercase letters, digits, `-` and `.`, at most 253 characters. As in
/// Kubernetes, the parts between dots have no length limit of their own.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

#[cfg(test)]
mod tests {
    use kube::core::Status;

    use super::*;

    #[test]
    fn checks_names() {
        let longest = "a".repeat(253);
        for name in ["a", "node-load", "v1.2", "0x", &"a".repeat(64), &longest] {
            assert!(is_valid_name(name), "{name}");
        }
        let long = "a".repeat(254);
        for name in [
            "", "Node", "-a", "a-", "a..b", ".a", "a_b", "a/b", "中文", &long,
        ] {
            assert!(!is_valid_name(name), "{name}");
        }
    }

    fn api_error(code: u16, reason: &str) -> kube::Error {
        kube::Error::Api(Box::new(Status::failure("failed", reason).with_code(code)))
    }

    #[test]
    fn maps_kubernetes_errors() {
        assert!(matches!(
            kube_error("t", api_error(409, "AlreadyExists")),
            Error::TemplateExists { .. }
        ));
        assert!(matches!(
            kube_error("t", api_error(409, "Conflict")),
            Error::TemplateConflict { .. }
        ));
        assert!(matches!(
            kube_error("t", api_error(404, "NotFound")),
            Error::TemplateNotFound { .. }
        ));
        assert!(matches!(
            kube_error("t", api_error(403, "Forbidden")),
            Error::Internal { .. }
        ));
    }
}
