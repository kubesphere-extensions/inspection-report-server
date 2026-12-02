//! Inspection records as the frontend submits them: the KubeEye objects it
//! reads from the Nexus inspection API, passed on unchanged. The server
//! reads no other service; this is its input contract.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Label KubeEye puts on a record naming its inspection task; the console
/// reads it when the record has no `spec.plan`.
pub const PLAN_NAME_LABEL: &str = "kubeeye.kubesphere.io/plan-name";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Platform,
    Cluster,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMeta {
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// An inspection record (KubeEye `InspectTask`). Fields the server does not
/// read are accepted and ignored.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct TaskDto {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: Option<TaskSpec>,
    #[serde(default)]
    pub status: Option<TaskStatus>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpec {
    #[serde(default)]
    pub plan: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub completion_time: Option<String>,
}

impl TaskDto {
    pub fn plan_name(&self) -> String {
        self.spec
            .as_ref()
            .and_then(|spec| spec.plan.clone())
            .filter(|plan| !plan.is_empty())
            .or_else(|| self.metadata.labels.get(PLAN_NAME_LABEL).cloned())
            .unwrap_or_default()
    }

    pub fn phase(&self) -> &str {
        self.status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            .unwrap_or("Pending")
    }

    /// Whether the run has ended, so its results no longer change.
    pub fn is_finished(&self) -> bool {
        matches!(self.phase(), "Succeeded" | "Failed")
    }
}

/// An inspection task (KubeEye `InspectPlan`).
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct PlanDto {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: Value,
}

impl PlanDto {
    pub fn rule_groups(&self) -> Vec<String> {
        self.spec
            .get("ruleNames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|rule| {
                rule.as_str()
                    .or_else(|| rule.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect()
    }
}

/// The KubeEye result of one cluster of a record.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct ClusterResultDto {
    pub cluster: String,
    #[serde(default)]
    pub provider: Option<String>,
    /// The `InspectResult` as KubeEye stored it (`type=json`).
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// The data of one report: a record, its inspection task and the results of
/// its clusters, as the Nexus inspection API returns them.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct RecordInput {
    /// The record (`GET .../tasks/{task}`).
    pub task: TaskDto,
    /// Its inspection task (`GET .../plans/{plan}`), when there is one.
    #[serde(default)]
    pub plan: Option<PlanDto>,
    /// The results of its clusters (`GET .../tasks/{task}/report?type=json`,
    /// the `items`). Required, so that a missing or misnamed field is not
    /// taken for a record without clusters; `[]` means none.
    pub results: Vec<ClusterResultDto>,
    /// Whether this is a platform or a cluster inspection.
    #[serde(default)]
    pub scope: Scope,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rule_groups_and_the_plan_label() {
        let plan: PlanDto = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "p" },
            "spec": { "ruleNames": [ { "name": "rules-a" }, "rules-b" ] }
        }))
        .unwrap();
        assert_eq!(plan.rule_groups(), ["rules-a", "rules-b"]);

        let input: RecordInput = serde_json::from_value(serde_json::json!({
            "task": {
                "apiVersion": "kubeeye.kubesphere.io/v1alpha2",
                "metadata": { "name": "t", "uid": "u", "labels": { PLAN_NAME_LABEL: "p" } },
                // KubeEye lists rules as objects; unread fields are ignored.
                "spec": { "ruleNames": [ { "name": "rules-a", "nodeName": "n1" } ] }
            },
            "results": []
        }))
        .unwrap();
        assert_eq!(input.task.plan_name(), "p");
        assert_eq!(input.scope, Scope::Platform);
        assert!(input.results.is_empty());

        let missing = serde_json::from_value::<RecordInput>(serde_json::json!({
            "task": { "metadata": { "name": "t" } },
            "items": []
        }));
        assert!(missing.unwrap_err().to_string().contains("results"));
    }
}
