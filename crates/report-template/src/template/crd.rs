//! The custom resources templates are stored as, in the namespace of the
//! template service. Helm installs their CRDs from the inspection charts'
//! `crds/` directories and never upgrades them, so the schemas stay loose:
//! unknown fields are kept, and the template service checks what the
//! objects hold. `deploy/crds/` holds the generated CRDs.

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// API group of the template resources.
pub const GROUP: &str = "inspection-report.nexus.kubesphere.io";

/// Annotation that records who created a template, as Nexus named them in
/// `X-Remote-User`.
pub const CREATED_BY: &str = "inspection-report.nexus.kubesphere.io/created-by";
/// Annotation that records who last changed a template or a default.
pub const UPDATED_BY: &str = "inspection-report.nexus.kubesphere.io/updated-by";

/// Object name prefix of platform templates; tenant templates will use
/// `tenant.<tenant>.`.
const PLATFORM_PREFIX: &str = "platform.";
/// Name of the pointer to the platform default template.
pub const PLATFORM_DEFAULT: &str = "platform";

/// A report template. The object name gives its scope and name:
/// `platform.<name>` is the platform template `<name>`.
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "inspection-report.nexus.kubesphere.io",
    version = "v1alpha1",
    kind = "ReportTemplate",
    namespaced,
    status = "ReportTemplateStatus",
    derive = "PartialEq",
    doc = "A report template. The object name gives its scope and name: platform.<name> is the platform template <name>."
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
/// The object named `platform` points at the platform default; with none,
/// or when the template it names is gone or does not load, reports use the
/// built-in `generic`.
// The lint takes the two columns' equal `type_` for a repeated attribute.
#[allow(clippy::duplicated_attributes)]
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "inspection-report.nexus.kubesphere.io",
    version = "v1alpha1",
    kind = "ReportTemplateDefault",
    namespaced,
    derive = "PartialEq",
    doc = "The default template of a scope. The object named platform points at the platform default.",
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
    /// `builtin` or `platform`. A string rather than an enum, so that
    /// installed CRDs take scopes added later.
    pub scope: String,
    pub name: String,
}

/// Scope of a built-in template in a [`TemplateTarget`].
pub const BUILTIN_SCOPE: &str = "builtin";
/// Scope of a platform template in a [`TemplateTarget`].
pub const PLATFORM_SCOPE: &str = "platform";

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

/// Object name of the platform template `name`.
pub fn platform_object(name: &str) -> String {
    format!("{PLATFORM_PREFIX}{name}")
}

/// The platform template an object name holds; none for other scopes and
/// for names no template can have.
pub fn platform_name(object: &str) -> Option<&str> {
    object
        .strip_prefix(PLATFORM_PREFIX)
        .filter(|name| is_valid_name(name))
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
    }

    #[test]
    fn names_objects_by_scope() {
        assert_eq!(platform_object("customized"), "platform.customized");
        assert_eq!(platform_name("platform.customized"), Some("customized"));
        for object in ["customized", "platform.", "platform.a.b", "tenant.t.a"] {
            assert_eq!(platform_name(object), None, "{object}");
        }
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
