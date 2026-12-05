//! Where templates are written: `ReportTemplate` objects in the namespace
//! the registry watches, and the `ReportTemplateDefault` pointer to the
//! platform default. The server writes them with its own service account;
//! Nexus decides who may call the write endpoints and names the caller,
//! whom the objects record.

use std::collections::BTreeMap;

use futures::future::BoxFuture;
use kube::{
    Api, Client, Resource,
    api::{DeleteParams, ObjectMeta, Patch, PatchParams, PostParams, Preconditions},
};
use serde_json::json;

use super::{
    crd::{
        CREATED_BY, PLATFORM_DEFAULT, ReportTemplate, ReportTemplateDefault, ReportTemplateSpec,
        TemplateTarget, UPDATED_BY, is_valid_name, platform_object,
    },
    registry::CustomSource,
};
use crate::error::{Error, Result};

/// Writes templates. Each call returns once the write is stored, with what
/// identifies it in the registry's watch. `actor` is the user Nexus names
/// in `X-Remote-User`, if any.
pub trait TemplateStore: Send + Sync {
    /// Stores a new platform template; fails with
    /// [`Error::TemplateExists`] when the name is taken.
    fn create(
        &self,
        name: String,
        source: String,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>>;

    /// Replaces the source of a template. With `version`, fails with
    /// [`Error::TemplateConflict`] unless the stored template still has
    /// that version.
    fn update(
        &self,
        name: String,
        source: String,
        version: Option<String>,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>>;

    /// Deletes a template and returns the version it deleted: the delete
    /// fails unless the template is still at that version.
    fn delete(&self, name: String) -> BoxFuture<'_, Result<String>>;

    /// Points the platform default at `target` and returns the pointer's
    /// version.
    fn set_default(
        &self,
        target: TemplateTarget,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<String>>;
}

/// Templates as custom resources of one namespace.
pub struct CrdStore {
    templates: Api<ReportTemplate>,
    defaults: Api<ReportTemplateDefault>,
}

/// Field manager of the server's writes.
const FIELD_MANAGER: &str = "inspection-report-server";

impl CrdStore {
    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            templates: Api::namespaced(client.clone(), namespace),
            defaults: Api::namespaced(client, namespace),
        }
    }

    /// The object of a platform template, unless it is being deleted.
    async fn get(&self, name: &str) -> Result<ReportTemplate> {
        // Anything else is no template, and must not reach the request
        // path.
        if !is_valid_name(name) {
            return Err(Error::TemplateNotFound {
                name: name.to_owned(),
            });
        }
        let object = self
            .templates
            .get_opt(&platform_object(name))
            .await
            .map_err(|error| kube_error(name, error))?;
        object
            .filter(|object| object.metadata.deletion_timestamp.is_none())
            .ok_or_else(|| Error::TemplateNotFound {
                name: name.to_owned(),
            })
    }
}

/// Records `actor` as the one who last changed `meta`; without one, drops
/// the record rather than keep someone else's.
fn record_update(meta: &mut ObjectMeta, actor: Option<String>) {
    let annotations = meta.annotations.get_or_insert_default();
    match actor {
        Some(actor) => annotations.insert(UPDATED_BY.to_owned(), actor),
        None => annotations.remove(UPDATED_BY),
    };
}

fn stored(name: &str, object: &ReportTemplate) -> Result<CustomSource> {
    CustomSource::from_object(object).ok_or_else(|| {
        Error::internal(format!(
            "the object of template {name} has an unexpected name or is being deleted"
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

impl TemplateStore for CrdStore {
    fn create(
        &self,
        name: String,
        source: String,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let annotations = actor
                .map(|actor| {
                    BTreeMap::from([
                        (CREATED_BY.to_owned(), actor.clone()),
                        (UPDATED_BY.to_owned(), actor),
                    ])
                })
                .unwrap_or_default();
            let mut object =
                ReportTemplate::new(&platform_object(&name), ReportTemplateSpec { source });
            object.metadata.annotations = Some(annotations);
            let created = self
                .templates
                .create(&PostParams::default(), &object)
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
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let mut object = self.get(&name).await?;
            // Replace exactly what was read: an empty resource version would
            // make the replace unconditional, so compare here and keep the
            // one read.
            if version
                .is_some_and(|version| object.meta().resource_version.as_ref() != Some(&version))
            {
                return Err(Error::TemplateConflict { name });
            }
            object.spec.source = source;
            record_update(&mut object.metadata, actor);
            // The resource version makes the replace fail if the object
            // changed since it was read.
            let replaced = self
                .templates
                .replace(&platform_object(&name), &PostParams::default(), &object)
                .await
                .map_err(|error| kube_error(&name, error))?;
            stored(&name, &replaced)
        })
    }

    fn delete(&self, name: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let object = self.get(&name).await?;
            // Delete the object checked above, not one recreated since.
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    resource_version: object.metadata.resource_version.clone(),
                    uid: object.metadata.uid.clone(),
                }),
                ..DeleteParams::default()
            };
            self.templates
                .delete(&platform_object(&name), &params)
                .await
                .map_err(|error| kube_error(&name, error))?;
            Ok(object.metadata.resource_version.unwrap_or_default())
        })
    }

    fn set_default(
        &self,
        target: TemplateTarget,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            // Apply creates or changes the pointer in one request. The
            // server owns the target and the record of who set it: leaving
            // the record out drops the one it made before.
            let annotations: BTreeMap<&str, String> =
                actor.map(|actor| (UPDATED_BY, actor)).into_iter().collect();
            let patch = json!({
                "apiVersion": "inspection-report.nexus.kubesphere.io/v1alpha1",
                "kind": "ReportTemplateDefault",
                "metadata": { "name": PLATFORM_DEFAULT, "annotations": annotations },
                "spec": { "template": target },
            });
            let params = PatchParams::apply(FIELD_MANAGER).force();
            let applied = self
                .defaults
                .patch(PLATFORM_DEFAULT, &params, &Patch::Apply(&patch))
                .await
                .map_err(|error| {
                    Error::internal(format!("cannot set the default report template: {error}"))
                })?;
            Ok(applied.metadata.resource_version.unwrap_or_default())
        })
    }
}

#[cfg(test)]
mod tests {
    use kube::core::Status;

    use super::*;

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

    #[test]
    fn records_who_changed_a_template() {
        let mut meta = ObjectMeta::default();
        record_update(&mut meta, Some("alice".into()));
        assert_eq!(meta.annotations.as_ref().unwrap()[UPDATED_BY], "alice");
        record_update(&mut meta, None);
        assert!(!meta.annotations.unwrap().contains_key(UPDATED_BY));
    }
}
