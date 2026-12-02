//! The data a template reads: one inspection record and the KubeEye results
//! of its clusters, normalized once so templates face structured data. Its
//! JSON Schema (`schemas/data-context.schema.json`) is the contract with
//! template authors.

pub mod prometheus;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::{
    engine::format::js_parse_number,
    nexus::{ClusterResultDto, PlanDto, Scope, ScopeParams, TaskDto},
};

/// Version of the data context contract. Bump it on breaking changes.
pub const DATA_CONTEXT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DataContext {
    pub schema_version: u32,
    /// Language the report renders in, such as `zh` or `en`.
    pub lang: String,
    /// Time zone of times in the report, such as `+08:00`; the `datetime`
    /// filter uses it.
    pub timezone: String,
    /// `platform` or `cluster` inspection.
    pub scope: Scope,
    pub task: TaskInfo,
    pub plan: PlanInfo,
    pub clusters: Vec<ClusterData>,
    /// Every issue of every cluster and result type in one list.
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskInfo {
    pub name: String,
    pub plan: String,
    /// `Pending`, `Running`, `Succeeded` or `Failed`.
    pub phase: String,
    /// RFC 3339 time.
    pub start_time: Option<String>,
    /// RFC 3339 time.
    pub end_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlanInfo {
    pub name: String,
    /// Rule groups the inspection task references.
    pub rule_groups: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClusterData {
    pub name: String,
    pub provider: Option<String>,
    /// Why the cluster's result could not be read; its other fields are empty.
    pub error: Option<String>,
    /// Number of checks by KubeEye rule type (`inspectRuleTotal`).
    pub rule_total: BTreeMap<String, i64>,
    /// Prometheus rules by rule name, with their samples parsed.
    pub prometheus: BTreeMap<String, PrometheusRule>,
    /// The following keep the fields of the KubeEye result type; `null` when
    /// the record has no result of that type.
    #[schemars(with = "Option<Value>")]
    pub opa: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub node_info: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub file_change: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub file_filter: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub sysctl: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub systemd: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub command: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub component: Option<Value>,
    #[schemars(with = "Option<Value>")]
    pub service_connect: Option<Value>,
    /// The `status` of the KubeEye result, such as its risk level counts.
    #[schemars(with = "Option<Value>")]
    pub status: Option<Value>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PrometheusRule {
    pub name: String,
    /// The PromQL query.
    pub rule: String,
    pub level: String,
    /// Whether any sample failed the rule.
    pub assert: bool,
    /// Whether the rule keeps its samples as data for reports.
    pub raw_data_enabled: bool,
    pub samples: Vec<PrometheusSample>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PrometheusSample {
    /// Labels of the sample, without `value`, `timestamp` and `metricName`.
    pub labels: BTreeMap<String, String>,
    /// The value as a number; `null` when it is not one.
    pub value: Option<f64>,
    /// The value as KubeEye wrote it.
    pub raw_value: Option<String>,
    pub metric_name: Option<String>,
    pub timestamp: Option<String>,
    pub assert: bool,
    /// The sample string as KubeEye stored it.
    pub raw: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub cluster: String,
    /// KubeEye rule type, as `ruleTotal` names it: `opa`, `promQL`,
    /// `filechange`, `filefilter`, `sysctl`, `systemd`, `customcommand`,
    /// `nodeinfo`, `serviceconnect` or `component`.
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub level: String,
    pub message: String,
    pub node: Option<String>,
    pub namespace: Option<String>,
    /// Kind of the Kubernetes resource, for `opa` findings.
    pub resource: Option<String>,
    /// Fields of the result type that the others lack, such as `path`,
    /// `reason`, `rule`, `command`, `mount`, `resourcesType` or `endpoint`.
    pub details: BTreeMap<String, String>,
}

pub struct ContextInput<'a> {
    pub lang: &'a str,
    pub timezone: &'a str,
    pub scope: &'a ScopeParams,
    pub task: &'a TaskDto,
    pub plan: Option<&'a PlanDto>,
    pub results: &'a [ClusterResultDto],
}

pub fn build(input: ContextInput<'_>) -> DataContext {
    let mut findings = Vec::new();
    let clusters = input
        .results
        .iter()
        .map(|item| cluster_data(item, &mut findings))
        .collect();
    let plan_name = input.task.plan_name();
    DataContext {
        schema_version: DATA_CONTEXT_VERSION,
        lang: input.lang.to_owned(),
        timezone: input.timezone.to_owned(),
        scope: input.scope.scope,
        task: TaskInfo {
            name: input.task.metadata.name.clone(),
            plan: plan_name.clone(),
            phase: input.task.phase().to_owned(),
            start_time: input
                .task
                .status
                .as_ref()
                .and_then(|s| s.start_time.clone()),
            end_time: input
                .task
                .status
                .as_ref()
                .and_then(|s| s.completion_time.clone()),
        },
        plan: PlanInfo {
            name: input
                .plan
                .map(|plan| plan.metadata.name.clone())
                .unwrap_or(plan_name),
            rule_groups: input.plan.map(PlanDto::rule_groups).unwrap_or_default(),
        },
        clusters,
        findings,
    }
}

fn cluster_data(item: &ClusterResultDto, findings: &mut Vec<Finding>) -> ClusterData {
    let mut data = ClusterData {
        name: item.cluster.clone(),
        provider: item.provider.clone().filter(|p| !p.is_empty()),
        error: item.error.clone().filter(|e| !e.is_empty()),
        rule_total: BTreeMap::new(),
        prometheus: BTreeMap::new(),
        opa: None,
        node_info: None,
        file_change: None,
        file_filter: None,
        sysctl: None,
        systemd: None,
        command: None,
        component: None,
        service_connect: None,
        status: None,
    };
    if data.error.is_some() {
        return data;
    }
    let Some(result) = &item.result else {
        data.error = Some("the cluster reported no result".to_owned());
        return data;
    };
    let spec = result.get("spec").cloned().unwrap_or(Value::Null);
    data.status = result.get("status").cloned();
    data.rule_total = spec
        .get("inspectRuleTotal")
        .and_then(Value::as_object)
        .map(|totals| {
            totals
                .iter()
                .map(|(key, value)| (key.clone(), value.as_i64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default();
    let field = |name: &str| spec.get(name).filter(|value| !value.is_null()).cloned();
    data.opa = field("opaResult");
    data.node_info = field("nodeInfo");
    data.file_change = field("fileChangeResult");
    data.file_filter = field("fileFilterResult");
    data.sysctl = field("sysctlResult");
    data.systemd = field("systemdResult");
    data.command = field("commandResult");
    data.component = field("componentResult");
    data.service_connect = field("serviceConnectResult");
    data.prometheus = prometheus_rules(spec.get("prometheusResult"));

    collect_findings(&data, findings);
    data
}

fn str_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn asserted(value: &Value) -> bool {
    value
        .get("assert")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn prometheus_rules(results: Option<&Value>) -> BTreeMap<String, PrometheusRule> {
    let mut rules: BTreeMap<String, PrometheusRule> = BTreeMap::new();
    for result in results.and_then(Value::as_array).into_iter().flatten() {
        let name = str_field(result, "name");
        let raw = str_field(result, "result");
        let assert = asserted(result);
        let mut pairs = prometheus::parse_sample(&raw).unwrap_or_default();
        let raw_value = pairs.remove("value");
        let sample = PrometheusSample {
            value: raw_value.as_deref().and_then(sample_number),
            raw_value,
            metric_name: pairs.remove("metricName"),
            timestamp: pairs.remove("timestamp"),
            labels: pairs,
            assert,
            raw,
        };
        let rule = rules.entry(name.clone()).or_insert_with(|| PrometheusRule {
            name,
            rule: str_field(result, "rule"),
            level: str_field(result, "level"),
            assert: false,
            raw_data_enabled: false,
            samples: Vec::new(),
        });
        rule.assert |= assert;
        rule.raw_data_enabled |= result
            .get("rawDataEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        rule.samples.push(sample);
    }
    rules
}

/// A sample value as a number; KubeEye writes Prometheus values as text.
fn sample_number(text: &str) -> Option<f64> {
    if text.trim().is_empty() {
        return None;
    }
    js_parse_number(text).filter(|value| value.is_finite())
}

fn collect_findings(data: &ClusterData, findings: &mut Vec<Finding>) {
    let cluster = data.name.as_str();
    let finding = |kind: &str, item: &Value, message: String, details: &[(&str, String)]| Finding {
        cluster: cluster.to_owned(),
        kind: kind.to_owned(),
        name: str_field(item, "name"),
        level: str_field(item, "level"),
        message,
        node: opt_field(item, "nodeName"),
        namespace: opt_field(item, "namespace"),
        resource: None,
        details: details
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    };
    let items = |value: &Option<Value>| -> Vec<Value> {
        value
            .as_ref()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    if let Some(opa) = &data.opa {
        for resource in opa
            .get("resourceResults")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for item in resource
                .get("resultItems")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let mut entry = finding(
                    "opa",
                    item,
                    str_field(item, "message"),
                    &[("reason", str_field(item, "reason"))],
                );
                entry.name = str_field(resource, "name");
                entry.namespace = opt_field(resource, "namespace");
                entry.resource = opt_field(resource, "resourceType");
                findings.push(entry);
            }
        }
    }
    for rule in data.prometheus.values() {
        for sample in rule.samples.iter().filter(|sample| sample.assert) {
            findings.push(Finding {
                cluster: cluster.to_owned(),
                kind: "promQL".to_owned(),
                name: rule.name.clone(),
                level: rule.level.clone(),
                message: sample.raw.clone(),
                node: sample
                    .labels
                    .get("node")
                    .or_else(|| sample.labels.get("instance"))
                    .cloned(),
                namespace: sample.labels.get("namespace").cloned(),
                resource: None,
                details: BTreeMap::from([("rule".to_owned(), rule.rule.clone())]),
            });
        }
    }
    for item in items(&data.file_change) {
        let issues = string_list(&item, "issues");
        if !issues.is_empty() {
            findings.push(finding(
                "filechange",
                &item,
                issues.join(","),
                &[("path", str_field(&item, "path"))],
            ));
        }
    }
    for item in items(&data.file_filter) {
        for issue in string_list(&item, "issues") {
            findings.push(finding(
                "filefilter",
                &item,
                issue,
                &[("path", str_field(&item, "path"))],
            ));
        }
    }
    for (kind, value) in [("sysctl", &data.sysctl), ("systemd", &data.systemd)] {
        for item in items(value).iter().filter(|item| asserted(item)) {
            findings.push(finding(kind, item, str_field(item, "value"), &[]));
        }
    }
    for item in items(&data.command).iter().filter(|item| asserted(item)) {
        findings.push(finding(
            "customcommand",
            item,
            str_field(item, "value"),
            &[("command", str_field(item, "command"))],
        ));
    }
    for item in items(&data.node_info).iter().filter(|item| asserted(item)) {
        // KubeEye tags the field `json:",inline"`, which Go's encoding/json
        // ignores on a named field, so the type and mount sit in an object.
        let resources = item.get("ResourcesType").unwrap_or(&Value::Null);
        findings.push(finding(
            "nodeinfo",
            item,
            str_field(item, "value"),
            &[
                ("resourcesType", str_field(resources, "type")),
                ("mount", str_field(resources, "mount")),
            ],
        ));
    }
    for item in items(&data.service_connect)
        .iter()
        .filter(|item| asserted(item))
    {
        findings.push(finding(
            "serviceconnect",
            item,
            str_field(item, "endpoint"),
            &[("endpoint", str_field(item, "endpoint"))],
        ));
    }
    for item in items(&data.component).iter().filter(|item| asserted(item)) {
        findings.push(finding("component", item, String::new(), &[]));
    }
}

fn string_list(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::nexus::{ObjectMeta, TaskSpec, TaskStatus};

    fn task() -> TaskDto {
        TaskDto {
            metadata: ObjectMeta {
                name: "task-1".into(),
                ..Default::default()
            },
            spec: Some(TaskSpec {
                plan: Some("plan-1".into()),
                ..Default::default()
            }),
            status: Some(TaskStatus {
                phase: Some("Succeeded".into()),
                start_time: Some("2026-11-30T08:00:00Z".into()),
                completion_time: None,
            }),
        }
    }

    #[test]
    fn normalizes_results_and_collects_findings() {
        let results = vec![
            ClusterResultDto {
                cluster: "host".into(),
                provider: None,
                error: None,
                result: Some(json!({
                    "spec": {
                        "inspectRuleTotal": { "prometheus": 2, "sysctl": 1 },
                        "prometheusResult": [
                            { "name": "node_load_15", "rule": "q", "level": "warning", "assert": true,
                              "result": "{\"metricName\"=\"node_load15\", \"node\"=\"n1\", \"timestamp\"=\"1\", \"value\"=\"12.5\"}" },
                            { "name": "node_load_15", "rule": "q", "level": "warning",
                              "result": "{\"node\"=\"n2\", \"value\"=\"0.5\"}" }
                        ],
                        "sysctlResult": [ { "name": "vm.swappiness", "nodeName": "n1", "value": "60", "assert": true } ],
                        "nodeInfo": [
                            { "name": "disk", "assert": true, "level": "warning", "nodeName": "n1", "value": "91%",
                              "ResourcesType": { "mount": "/var", "type": "filesystem" } }
                        ]
                    }
                })),
            },
            ClusterResultDto {
                cluster: "member".into(),
                provider: Some("aws".into()),
                error: Some("timeout".into()),
                result: None,
            },
        ];
        let scope = ScopeParams::platform();
        let context = build(ContextInput {
            lang: "zh",
            timezone: "+00:00",
            scope: &scope,
            task: &task(),
            plan: None,
            results: &results,
        });

        let host = &context.clusters[0];
        let load = &host.prometheus["node_load_15"];
        assert!(load.assert);
        assert_eq!(load.samples.len(), 2);
        assert_eq!(load.samples[0].value, Some(12.5));
        assert_eq!(load.samples[0].labels["node"], "n1");
        assert_eq!(load.samples[0].metric_name.as_deref(), Some("node_load15"));
        assert_eq!(host.rule_total["prometheus"], 2);
        assert!(host.sysctl.is_some());
        assert!(host.opa.is_none());

        assert_eq!(context.clusters[1].error.as_deref(), Some("timeout"));
        assert_eq!(context.plan.name, "plan-1");

        let kinds: Vec<_> = context.findings.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(kinds, ["promQL", "sysctl", "nodeinfo"]);
        assert_eq!(context.findings[0].node.as_deref(), Some("n1"));
        let node = &context.findings[2];
        assert_eq!(node.details["resourcesType"], "filesystem");
        assert_eq!(node.details["mount"], "/var");
    }
}
