//! Where templates are written: `ReportTemplate` objects in the namespace
//! the registry watches, and the `ReportTemplateDefault` pointer to the
//! platform default. The server writes them with its own service account;
//! Nexus decides who may call the write endpoints and names the caller,
//! whom the objects record.

use std::collections::BTreeMap;

use futures::future::BoxFuture;
use kube::{
    Api, Client, Resource,
    api::{DeleteParams, Patch, PatchParams, PostParams, Preconditions},
};
use serde_json::{Value, json};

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

/// The merge patch that replaces a template's source and records `actor`
/// as the one who last changed it; without one, a null drops the record
/// rather than keep someone else's. It touches nothing else, so fields a
/// later version adds to the spec survive. The resource version makes the
/// patch fail if the object changed since it was read.
fn update_patch(resource_version: Option<&str>, source: &str, actor: Option<&str>) -> Value {
    json!({
        "metadata": {
            "resourceVersion": resource_version,
            "annotations": { UPDATED_BY: actor },
        },
        "spec": { "source": source },
    })
}

/// The apply configuration of the platform default pointer. The server
/// owns the target and its record of who set it; without `actor` the record
/// is left out, which drops the one the server made before. A record
/// another field manager wrote stays.
fn default_apply(target: &TemplateTarget, actor: Option<&str>) -> Value {
    let mut metadata = json!({ "name": PLATFORM_DEFAULT });
    if let Some(actor) = actor {
        metadata["annotations"] = json!({ UPDATED_BY: actor });
    }
    json!({
        "apiVersion": ReportTemplateDefault::api_version(&()),
        "kind": ReportTemplateDefault::kind(&()),
        "metadata": metadata,
        "spec": { "template": target },
    })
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
            let object = self.get(&name).await?;
            // Patch exactly what was read: an empty resource version would
            // make the patch unconditional, so compare here and send the one
            // read.
            let read = object.meta().resource_version.as_deref();
            if version.is_some_and(|version| read != Some(version.as_str())) {
                return Err(Error::TemplateConflict { name });
            }
            let patch = update_patch(read, &source, actor.as_deref());
            let patched = self
                .templates
                .patch(
                    &platform_object(&name),
                    &PatchParams::default(),
                    &Patch::Merge(&patch),
                )
                .await
                .map_err(|error| kube_error(&name, error))?;
            stored(&name, &patched)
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
            // Apply creates or changes the pointer in one request.
            let patch = default_apply(&target, actor.as_deref());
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
    fn updates_only_the_source_and_who_changed_it() {
        assert_eq!(
            update_patch(Some("7"), "title: x", Some("alice")),
            json!({
                "metadata": {
                    "resourceVersion": "7",
                    "annotations": { UPDATED_BY: "alice" },
                },
                "spec": { "source": "title: x" },
            })
        );
        // A null removes the record in a merge patch.
        let patch = update_patch(Some("7"), "title: x", None);
        assert_eq!(
            patch["metadata"]["annotations"],
            json!({ UPDATED_BY: null })
        );
    }

    #[test]
    fn applies_the_default_with_or_without_who_set_it() {
        let target = TemplateTarget {
            scope: "platform".into(),
            name: "mine".into(),
        };
        assert_eq!(
            default_apply(&target, Some("alice")),
            json!({
                "apiVersion": "inspection-report.nexus.kubesphere.io/v1alpha1",
                "kind": "ReportTemplateDefault",
                "metadata": {
                    "name": "platform",
                    "annotations": { UPDATED_BY: "alice" },
                },
                "spec": { "template": { "scope": "platform", "name": "mine" } },
            })
        );
        // Left out, not an empty map the server would come to own.
        assert_eq!(
            default_apply(&target, None)["metadata"],
            json!({ "name": "platform" })
        );
    }
}
