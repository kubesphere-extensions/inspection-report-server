//! Reads inspection records from the Nexus inspection API with the caller's
//! credentials, so the API decides what the caller may read. The paths
//! follow the console's provisional contract until the backend delivers it.

use std::{collections::BTreeMap, time::Duration};

use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// Annotation of an inspection task naming its report template.
pub const REPORT_TEMPLATE_ANNOTATION: &str = "inspection.nexus.kubesphere.io/report-template";

/// Label KubeEye puts on a record naming its inspection task; the console
/// reads it when the record has no `spec.plan`.
pub const PLAN_NAME_LABEL: &str = "kubeeye.kubesphere.io/plan-name";

const INSPECTION_API: &str = "kapis/inspection.nexus.kubesphere.io/v1alpha1/services/inspection";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Platform,
    Cluster,
}

/// The inspection a request belongs to, as the console passes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Default)]
pub struct ScopeParams {
    #[serde(default)]
    pub scope: Scope,
    pub tenant: Option<String>,
    pub region: Option<String>,
}

impl ScopeParams {
    pub fn platform() -> Self {
        Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        if self.scope == Scope::Cluster && (self.tenant.is_none() || self.region.is_none()) {
            return Err(Error::bad_request(
                "cluster inspection needs tenant and region",
            ));
        }
        Ok(())
    }

    fn query(&self) -> Vec<(&'static str, String)> {
        let mut query = vec![(
            "scope",
            match self.scope {
                Scope::Platform => "platform",
                Scope::Cluster => "cluster",
            }
            .to_owned(),
        )];
        if self.scope == Scope::Cluster {
            if let Some(tenant) = &self.tenant {
                query.push(("tenant", tenant.clone()));
            }
            if let Some(region) = &self.region {
                query.push(("region", region.clone()));
            }
        }
        query
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMeta {
    pub name: String,
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(default)]
    pub resource_version: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

/// An inspection record (KubeEye `InspectTask`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TaskDto {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: Option<TaskSpec>,
    #[serde(default)]
    pub status: Option<TaskStatus>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpec {
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub rule_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PlanDto {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: Value,
}

impl PlanDto {
    pub fn report_template(&self) -> Option<&str> {
        self.metadata
            .annotations
            .get(REPORT_TEMPLATE_ANNOTATION)
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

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
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
struct ClusterResultsDto {
    #[serde(default)]
    items: Vec<ClusterResultDto>,
}

/// Where the records come from; the server reads the Nexus inspection API,
/// tests read fixtures.
pub trait InspectionSource: Send + Sync {
    fn task<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<TaskDto>>;

    /// The inspection task, or `None` when it no longer exists.
    fn plan<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<PlanDto>>>;

    fn results<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        task: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ClusterResultDto>>>;
}

pub struct NexusClient {
    http: reqwest::Client,
    base: String,
}

impl NexusClient {
    pub fn new(base: &str, timeout: Duration) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| Error::internal(format!("cannot build the HTTP client: {error}")))?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
        })
    }

    fn url(&self, segments: &[&str]) -> String {
        let mut url = format!("{}/{INSPECTION_API}", self.base);
        for segment in segments {
            url.push('/');
            url.push_str(&encode_segment(segment));
        }
        url
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        auth: &str,
        scope: &ScopeParams,
        segments: &[&str],
        extra: &[(&'static str, String)],
    ) -> Result<T> {
        let mut query = scope.query();
        query.extend_from_slice(extra);
        let response = self
            .http
            .get(self.url(segments))
            .header(reqwest::header::AUTHORIZATION, auth)
            .query(&query)
            .send()
            .await
            .map_err(|error| {
                Error::upstream(502, format!("cannot reach the inspection API: {error}"))
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::upstream(
                status.as_u16(),
                upstream_message(&body, status),
            ));
        }
        response.json::<T>().await.map_err(|error| {
            Error::upstream(502, format!("unexpected inspection API response: {error}"))
        })
    }
}

impl InspectionSource for NexusClient {
    fn task<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<TaskDto>> {
        Box::pin(async move { self.get(auth, scope, &["tasks", name], &[]).await })
    }

    fn plan<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<PlanDto>>> {
        Box::pin(async move {
            match self.get(auth, scope, &["plans", name], &[]).await {
                Ok(plan) => Ok(Some(plan)),
                Err(Error::Upstream { status: 404, .. }) => Ok(None),
                Err(error) => Err(error),
            }
        })
    }

    fn results<'a>(
        &'a self,
        auth: &'a str,
        scope: &'a ScopeParams,
        task: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ClusterResultDto>>> {
        Box::pin(async move {
            let response: ClusterResultsDto = self
                .get(
                    auth,
                    scope,
                    &["tasks", task, "report"],
                    &[("type", "json".to_owned())],
                )
                .await?;
            Ok(response.items)
        })
    }
}

fn upstream_message(body: &str, status: reqwest::StatusCode) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|json| {
            json.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|message| !message.is_empty())
        .or_else(|| {
            Some(body.trim().to_owned()).filter(|text| !text.is_empty() && text.len() < 512)
        })
        .unwrap_or_else(|| format!("inspection API returned {status}"))
}

/// Percent-encodes a path segment.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_paths_and_queries() {
        let client = NexusClient::new("http://nexus/", Duration::from_secs(1)).unwrap();
        assert_eq!(
            client.url(&["tasks", "a b", "report"]),
            "http://nexus/kapis/inspection.nexus.kubesphere.io/v1alpha1/services/inspection/tasks/a%20b/report"
        );
        let scope = ScopeParams {
            scope: Scope::Cluster,
            tenant: Some("t1".into()),
            region: Some("r1".into()),
        };
        assert_eq!(
            scope.query(),
            vec![
                ("scope", "cluster".to_owned()),
                ("tenant", "t1".to_owned()),
                ("region", "r1".to_owned())
            ]
        );
        assert!(
            ScopeParams {
                scope: Scope::Cluster,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn reads_the_plan_annotation_and_rule_groups() {
        let plan: PlanDto = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "p", "annotations": { REPORT_TEMPLATE_ANNOTATION: "cmft" } },
            "spec": { "ruleNames": [ { "name": "rules-a" }, "rules-b" ] }
        }))
        .unwrap();
        assert_eq!(plan.report_template(), Some("cmft"));
        assert_eq!(plan.rule_groups(), ["rules-a", "rules-b"]);
    }
}
