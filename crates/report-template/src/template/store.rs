//! Where templates are written: `ReportTemplate` objects in the namespace
//! the registry watches, and the `ReportTemplateDefault` pointers to the
//! platform's and each tenant's default. The server writes them with its
//! own service account; Nexus decides who may call the write endpoints and
//! names the caller, whom the objects record. A tenant's objects are owned
//! by its `Tenant`, so they go when the tenant does.

use std::collections::BTreeMap;

use futures::future::BoxFuture;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::{
    Api, Client, Resource, ResourceExt,
    api::{DeleteParams, Patch, PatchParams, PostParams, Preconditions},
    core::{ApiResource, DynamicObject, GroupVersionKind},
};
use serde_json::{Value, json};

use super::{
    crd::{
        CREATED_BY, ReportTemplate, ReportTemplateDefault, ReportTemplateSpec, Scope,
        TemplateTarget, UPDATED_BY, is_valid_name,
    },
    registry::CustomSource,
};
use crate::error::{Error, Result};

/// Writes templates and default pointers. Each call returns once the write
/// is stored, with what identifies it in the registry's watch. `scope` is
/// the platform's or a tenant's; `actor` is the user Nexus names in
/// `X-Remote-User`, if any.
pub trait TemplateStore: Send + Sync {
    /// Stores a new template; fails with [`Error::TemplateExists`] when the
    /// name is taken in the scope.
    fn create(
        &self,
        scope: Scope,
        name: String,
        source: String,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>>;

    /// Replaces the source of a template. With `version`, fails with
    /// [`Error::TemplateConflict`] unless the stored template still has
    /// that version.
    fn update(
        &self,
        scope: Scope,
        name: String,
        source: String,
        version: Option<String>,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>>;

    /// Deletes a template and returns the version it deleted: the delete
    /// fails unless the template is still at that version.
    fn delete(&self, scope: Scope, name: String) -> BoxFuture<'_, Result<String>>;

    /// Points the default of `owner` at `target` and returns the pointer's
    /// version.
    fn set_default(
        &self,
        owner: Scope,
        target: TemplateTarget,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<String>>;

    /// Deletes the default pointer of `owner` and returns the version it
    /// deleted; none when there was none.
    fn remove_default(&self, owner: Scope) -> BoxFuture<'_, Result<Option<String>>>;
}

/// Templates as custom resources of one namespace.
pub struct CrdStore {
    templates: Api<ReportTemplate>,
    defaults: Api<ReportTemplateDefault>,
    tenants: Api<DynamicObject>,
}

/// Field manager of the server's writes.
const FIELD_MANAGER: &str = "inspection-report-server";

/// The Nexus tenant, which owns its templates and default pointer.
fn tenant_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "tenant.nexus.kubesphere.io",
        "v1alpha1",
        "Tenant",
    ))
}

impl CrdStore {
    pub fn new(client: Client, namespace: &str) -> Self {
        Self {
            templates: Api::namespaced(client.clone(), namespace),
            defaults: Api::namespaced(client.clone(), namespace),
            tenants: Api::all_with(client, &tenant_resource()),
        }
    }

    /// The object of a template, unless it is being deleted.
    async fn get(&self, scope: &Scope, name: &str) -> Result<ReportTemplate> {
        let not_found = || Error::TemplateNotFound {
            name: name.to_owned(),
        };
        // Anything else is no template, and must not reach the request
        // path.
        if !is_valid_name(name) {
            return Err(not_found());
        }
        let object = scope.object(name).ok_or_else(not_found)?;
        let object = self
            .templates
            .get_opt(&object)
            .await
            .map_err(|error| kube_error(name, error))?;
        object
            .filter(|object| object.metadata.deletion_timestamp.is_none())
            .ok_or_else(not_found)
    }

    /// The owner reference of `scope`'s objects: its tenant, which must
    /// exist and not be being deleted; none for the platform.
    async fn owner(&self, scope: &Scope) -> Result<Option<OwnerReference>> {
        let Some(tenant) = scope.tenant() else {
            return Ok(None);
        };
        let object =
            self.tenants.get_opt(tenant).await.map_err(|error| {
                Error::internal(format!("cannot read tenant {tenant}: {error}"))
            })?;
        let object = object
            .filter(|object| object.metadata.deletion_timestamp.is_none())
            .ok_or_else(|| Error::TenantNotFound {
                tenant: tenant.to_owned(),
            })?;
        Ok(Some(owner_reference(tenant, object.metadata.uid)?))
    }
}

/// Name of the default pointer of `owner`.
fn default_object(owner: &Scope) -> Result<String> {
    match owner {
        Scope::Builtin => Err(Error::internal("built-in templates have no default")),
        Scope::Platform | Scope::Tenant(_) => owner.default_object().ok_or_else(|| {
            Error::bad_request("the tenant name is too long for a default template")
        }),
    }
}

fn owner_reference(tenant: &str, uid: Option<String>) -> Result<OwnerReference> {
    let resource = tenant_resource();
    Ok(OwnerReference {
        api_version: resource.api_version,
        kind: resource.kind,
        name: tenant.to_owned(),
        uid: uid.ok_or_else(|| Error::internal(format!("tenant {tenant} has no UID")))?,
        ..OwnerReference::default()
    })
}

/// The object name of a template, or why it cannot have one.
fn object_name(scope: &Scope, name: &str) -> Result<String> {
    scope.object(name).ok_or_else(|| {
        Error::bad_request(format!(
            "template name {name:?} is too long for the tenant's name"
        ))
    })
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

/// The apply configuration of a default pointer. The server owns the
/// target, the owner reference and its record of who set it; without
/// `actor` the record is left out, which drops the one the server made
/// before. A record another field manager wrote stays.
fn default_apply(
    object: &str,
    owner: Option<&OwnerReference>,
    target: &TemplateTarget,
    actor: Option<&str>,
) -> Value {
    let mut metadata = json!({ "name": object });
    if let Some(actor) = actor {
        metadata["annotations"] = json!({ UPDATED_BY: actor });
    }
    if let Some(owner) = owner {
        metadata["ownerReferences"] = json!([owner]);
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
        scope: Scope,
        name: String,
        source: String,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let object_name = object_name(&scope, &name)?;
            let annotations = actor
                .map(|actor| {
                    BTreeMap::from([
                        (CREATED_BY.to_owned(), actor.clone()),
                        (UPDATED_BY.to_owned(), actor),
                    ])
                })
                .unwrap_or_default();
            let mut object = ReportTemplate::new(&object_name, ReportTemplateSpec { source });
            object.metadata.annotations = Some(annotations);
            object.metadata.owner_references = self.owner(&scope).await?.map(|owner| vec![owner]);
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
        scope: Scope,
        name: String,
        source: String,
        version: Option<String>,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<CustomSource>> {
        Box::pin(async move {
            let object = self.get(&scope, &name).await?;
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
                    &object.name_any(),
                    &PatchParams::default(),
                    &Patch::Merge(&patch),
                )
                .await
                .map_err(|error| kube_error(&name, error))?;
            stored(&name, &patched)
        })
    }

    fn delete(&self, scope: Scope, name: String) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let object = self.get(&scope, &name).await?;
            // Delete the object checked above, not one recreated since.
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    resource_version: object.metadata.resource_version.clone(),
                    uid: object.metadata.uid.clone(),
                }),
                ..DeleteParams::default()
            };
            self.templates
                .delete(&object.name_any(), &params)
                .await
                .map_err(|error| kube_error(&name, error))?;
            Ok(object.metadata.resource_version.unwrap_or_default())
        })
    }

    fn set_default(
        &self,
        owner: Scope,
        target: TemplateTarget,
        actor: Option<String>,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let object = default_object(&owner)?;
            let reference = self.owner(&owner).await?;
            // Apply creates or changes the pointer in one request.
            let patch = default_apply(&object, reference.as_ref(), &target, actor.as_deref());
            let params = PatchParams::apply(FIELD_MANAGER).force();
            let applied = self
                .defaults
                .patch(&object, &params, &Patch::Apply(&patch))
                .await
                .map_err(|error| {
                    Error::internal(format!("cannot set the default report template: {error}"))
                })?;
            Ok(applied.metadata.resource_version.unwrap_or_default())
        })
    }

    fn remove_default(&self, owner: Scope) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            let object = default_object(&owner)?;
            let failed = |error: kube::Error| {
                Error::internal(format!(
                    "cannot remove the default report template: {error}"
                ))
            };
            // One being deleted is gone already, as the watch sees it.
            let pointer = self.defaults.get_opt(&object).await.map_err(failed)?;
            let Some(pointer) =
                pointer.filter(|pointer| pointer.metadata.deletion_timestamp.is_none())
            else {
                return Ok(None);
            };
            // Delete the pointer read, so the version answers for it.
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    resource_version: pointer.metadata.resource_version.clone(),
                    uid: pointer.metadata.uid.clone(),
                }),
                ..DeleteParams::default()
            };
            match self.defaults.delete(&object, &params).await {
                Ok(_) => Ok(pointer.metadata.resource_version),
                // Removed meanwhile, by someone else: nothing to wait for.
                Err(kube::Error::Api(status)) if status.is_not_found() => Ok(None),
                Err(kube::Error::Api(status)) if status.is_conflict() => {
                    Err(Error::DefaultConflict)
                }
                Err(error) => Err(failed(error)),
            }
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
            default_apply("platform", None, &target, Some("alice")),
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
            default_apply("platform", None, &target, None)["metadata"],
            json!({ "name": "platform" })
        );
    }

    #[test]
    fn makes_tenants_own_their_objects() {
        let owner = owner_reference("t1", Some("uid-t1".into())).unwrap();
        assert_eq!(
            serde_json::to_value(&owner).unwrap(),
            json!({
                "apiVersion": "tenant.nexus.kubesphere.io/v1alpha1",
                "kind": "Tenant",
                "name": "t1",
                "uid": "uid-t1",
            })
        );
        let target = TemplateTarget {
            scope: "tenant".into(),
            name: "mine".into(),
        };
        assert_eq!(
            default_apply("tenant.t1", Some(&owner), &target, None)["metadata"],
            json!({ "name": "tenant.t1", "ownerReferences": [owner] })
        );
        assert!(owner_reference("t1", None).is_err());
    }
}
