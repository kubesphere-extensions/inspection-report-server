//! The custom resources templates are stored as, in the namespace of the
//! template service. Helm installs their CRDs from the inspection charts'
//! `crds/` directories and never upgrades them, so the schemas stay loose:
//! unknown fields are kept, and the template service checks what the
//! objects hold. `deploy/crds/` holds the generated CRDs.

use kube::CustomResource;
use report_document::TemplateScope;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// API group of the template resources.
pub const GROUP: &str = "inspection-report.nexus.kubesphere.io";

/// Annotation that records who created a template, as Nexus named them in
/// `X-Remote-User`.
pub const CREATED_BY: &str = "inspection-report.nexus.kubesphere.io/created-by";
/// Annotation that records who last changed a template or a default.
pub const UPDATED_BY: &str = "inspection-report.nexus.kubesphere.io/updated-by";

/// A report template. The object name gives its scope and name:
/// `platform.<name>` is the platform template `<name>` and
/// `tenant.<tenant>.<name>` the template `<name>` of tenant `<tenant>`.
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "inspection-report.nexus.kubesphere.io",
    version = "v1alpha1",
    kind = "ReportTemplate",
    namespaced,
    status = "ReportTemplateStatus",
    derive = "PartialEq",
    doc = "A report template. The object name gives its scope and name: platform.<name> is the platform template <name>, tenant.<tenant>.<name> the template <name> of a tenant."
)]
#[schemars(extend("x-kubernetes-preserve-unknown-fields" = true))]
pub struct ReportTemplateSpec {
    /// The template, as YAML. The template service checks it when it loads
    /// the object and keeps the last version that loaded.
    pub source: String,
}

/// Reserved: the CRD cannot change once installed, so the status
/// subresource is declared before anything reports a status.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[schemars(extend("x-kubernetes-preserve-unknown-fields" = true))]
pub struct ReportTemplateStatus {}

/// The default template of a scope, which reports use when they name none.
/// The object named `platform` points at the platform default and
/// `tenant.<tenant>` at a tenant's. With none, or when the template it
/// names is gone or does not load, a tenant's reports use the platform
/// default, and the platform's the built-in `generic`.
// The lint takes the two columns' equal `type_` for a repeated attribute.
#[allow(clippy::duplicated_attributes)]
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "inspection-report.nexus.kubesphere.io",
    version = "v1alpha1",
    kind = "ReportTemplateDefault",
    namespaced,
    derive = "PartialEq",
    doc = "The default template of a scope. The object named platform points at the platform default, tenant.<tenant> at a tenant's.",
    printcolumn(name = "Scope", type_ = "string", json_path = ".spec.template.scope"),
    printcolumn(name = "Template", type_ = "string", json_path = ".spec.template.name")
)]
#[schemars(extend("x-kubernetes-preserve-unknown-fields" = true))]
pub struct ReportTemplateDefaultSpec {
    pub template: TemplateTarget,
}

/// A template by scope and name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[schemars(extend("x-kubernetes-preserve-unknown-fields" = true))]
pub struct TemplateTarget {
    /// `builtin`, `platform` or, for a tenant's default, `tenant`: one of
    /// the tenant's own templates. A string rather than an enum, so that
    /// installed CRDs take scopes added later.
    pub scope: String,
    pub name: String,
}

/// Whose a custom template or a default pointer is, and so its object
/// name. Built-in templates have no object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Builtin,
    Platform,
    Tenant(String),
}

const PLATFORM: &str = "platform";
const TENANT_PREFIX: &str = "tenant.";

impl Scope {
    /// The scope as requests and documents name it, without the tenant.
    pub fn kind(&self) -> TemplateScope {
        match self {
            Scope::Builtin => TemplateScope::Builtin,
            Scope::Platform => TemplateScope::Platform,
            Scope::Tenant(_) => TemplateScope::Tenant,
        }
    }

    /// The scope a request names, seen from the route of `tenant`; none
    /// for `tenant` on a platform route.
    pub fn of(kind: TemplateScope, tenant: Option<&str>) -> Option<Self> {
        match kind {
            TemplateScope::Builtin => Some(Scope::Builtin),
            TemplateScope::Platform => Some(Scope::Platform),
            TemplateScope::Tenant => tenant.map(|tenant| Scope::Tenant(tenant.to_owned())),
        }
    }

    /// The scope of a route: a tenant's, or the platform's.
    pub fn of_route(tenant: Option<&str>) -> Self {
        tenant.map_or(Scope::Platform, |tenant| Scope::Tenant(tenant.to_owned()))
    }

    pub fn tenant(&self) -> Option<&str> {
        match self {
            Scope::Tenant(tenant) => Some(tenant),
            _ => None,
        }
    }

    /// Object name of the template `name` of this scope; none for built-ins
    /// and for names longer than Kubernetes takes.
    pub fn object(&self, name: &str) -> Option<String> {
        let object = match self {
            Scope::Builtin => return None,
            Scope::Platform => format!("{PLATFORM}.{name}"),
            Scope::Tenant(tenant) => format!("{TENANT_PREFIX}{tenant}.{name}"),
        };
        (object.len() <= 253).then_some(object)
    }

    /// The scope and template an object name holds; none for names no
    /// template can have.
    pub fn of_object(object: &str) -> Option<(Self, &str)> {
        let (scope, name) = if let Some(name) = object.strip_prefix("platform.") {
            (Scope::Platform, name)
        } else {
            // Template names have no dots, so the last one ends the tenant.
            let (tenant, name) = object.strip_prefix(TENANT_PREFIX)?.rsplit_once('.')?;
            if !is_tenant_name(tenant) {
                return None;
            }
            (Scope::Tenant(tenant.to_owned()), name)
        };
        is_valid_name(name).then_some((scope, name))
    }

    /// Name of the default pointer of this scope; none for built-ins and
    /// for tenant names too long for one.
    pub fn default_object(&self) -> Option<String> {
        let object = match self {
            Scope::Builtin => return None,
            Scope::Platform => PLATFORM.to_owned(),
            Scope::Tenant(tenant) => format!("{TENANT_PREFIX}{tenant}"),
        };
        (object.len() <= 253).then_some(object)
    }

    /// The scope a default pointer's name is of.
    pub fn of_default(object: &str) -> Option<Self> {
        if object == PLATFORM {
            return Some(Scope::Platform);
        }
        let tenant = object.strip_prefix(TENANT_PREFIX)?;
        is_tenant_name(tenant).then(|| Scope::Tenant(tenant.to_owned()))
    }
}

/// Whether `name` can name a tenant: a DNS subdomain, as cluster-scoped
/// objects are named, whose labels are each a DNS label.
pub fn is_tenant_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(is_valid_name)
}

/// Whether `name` can name a template: a DNS label, 1 to 63 lowercase
/// letters, digits and `-`, starting and ending with a letter or digit, so
/// that object names such as `tenant.<tenant>.<name>` split unambiguously.
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kube::CustomResourceExt;

    use super::*;

    #[test]
    fn checks_names() {
        for name in ["a", "customized", "node-load-2", &"a".repeat(63)] {
            assert!(is_valid_name(name), "{name}");
        }
        for name in ["", "-a", "a-", "A", "a.b", "a_b", "模板", &"a".repeat(64)] {
            assert!(!is_valid_name(name), "{name}");
        }
        let long = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
        for name in ["t1", "a.b", "a-b.c", &long] {
            assert!(is_tenant_name(name), "{name}");
        }
        let too_long = format!("{long}a");
        for name in [
            "",
            "a..b",
            ".a",
            "a.",
            "-a.b",
            "a.b-",
            "A",
            &"a".repeat(64),
            &too_long,
        ] {
            assert!(!is_tenant_name(name), "{name}");
        }
    }

    #[test]
    fn names_objects_by_scope() {
        let tenant = |name: &str| Scope::Tenant(name.into());
        let cases = [
            (Scope::Platform, "customized", "platform.customized"),
            (tenant("t1"), "mine", "tenant.t1.mine"),
            (tenant("a.b"), "mine", "tenant.a.b.mine"),
        ];
        for (scope, name, object) in cases {
            assert_eq!(scope.object(name).as_deref(), Some(object));
            assert_eq!(Scope::of_object(object), Some((scope, name)));
        }
        assert_eq!(Scope::Builtin.object("generic"), None);
        assert_eq!(tenant(&"a".repeat(250)).object("mine"), None);
        for object in [
            "customized",
            "platform.",
            "platform.a.b",
            "tenant.mine",
            "tenant..mine",
            "tenant.T.mine",
            "tenant.t.Mine",
        ] {
            assert_eq!(Scope::of_object(object), None, "{object}");
        }
    }

    #[test]
    fn names_default_pointers_by_scope() {
        assert_eq!(
            Scope::Platform.default_object().as_deref(),
            Some("platform")
        );
        assert_eq!(
            Scope::Tenant("t1".into()).default_object().as_deref(),
            Some("tenant.t1")
        );
        assert_eq!(Scope::of_default("platform"), Some(Scope::Platform));
        assert_eq!(
            Scope::of_default("tenant.t1"),
            Some(Scope::Tenant("t1".into()))
        );
        for object in ["tenant.", "tenant.T", "other"] {
            assert_eq!(Scope::of_default(object), None, "{object}");
        }
        let tenant = |name: String| Scope::Tenant(name);
        let long = format!("{}.{}", "a".repeat(63), "a".repeat(182));
        assert_eq!(
            tenant(long.clone()).default_object().map(|o| o.len()),
            Some(253)
        );
        assert_eq!(tenant(format!("{long}a")).default_object(), None);
    }

    #[test]
    fn scopes_requests_by_route() {
        assert_eq!(Scope::of(TemplateScope::Tenant, None), None);
        assert_eq!(
            Scope::of(TemplateScope::Tenant, Some("t1")),
            Some(Scope::Tenant("t1".into()))
        );
        assert_eq!(
            Scope::of(TemplateScope::Platform, Some("t1")),
            Some(Scope::Platform)
        );
        assert_eq!(Scope::of_route(None), Scope::Platform);
    }

    /// The CRDs in `deploy/crds/` match the types; regenerate them with
    /// `UPDATE_SCHEMAS=1 cargo test crds_are_current`.
    #[test]
    fn crds_are_current() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/crds");
        let crds = [
            ("reporttemplates.yaml", ReportTemplate::crd()),
            ("reporttemplatedefaults.yaml", ReportTemplateDefault::crd()),
        ];
        let update = std::env::var_os("UPDATE_SCHEMAS").is_some();
        let mut stale = Vec::new();
        for (file, crd) in crds {
            assert_eq!(crd.spec.group, GROUP);
            let yaml = format!(
                "# Generated from crates/report-template/src/template/crd.rs by\n\
                 # `UPDATE_SCHEMAS=1 cargo test crds_are_current`; do not edit.\n{}",
                serde_yaml::to_string(&crd).unwrap()
            );
            let path = dir.join(file);
            if update {
                std::fs::write(&path, &yaml).unwrap();
            } else if std::fs::read_to_string(&path).ok().as_deref() != Some(yaml.as_str()) {
                stale.push(file);
            }
        }
        assert!(
            stale.is_empty(),
            "stale CRDs {stale:?}; run `UPDATE_SCHEMAS=1 cargo test crds_are_current`"
        );
    }
}
