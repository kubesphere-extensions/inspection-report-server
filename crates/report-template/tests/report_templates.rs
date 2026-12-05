//! The templates this repository ships, the built-in `generic` and the
//! `customized` one deployed from `deploy/templates/`, against a cmft-like
//! record. Expected cells follow
//! the console's TypeScript report code (`customized-report.mappers.ts` and
//! `customized-report-document.ts` of kubesphere-nexus-console) applied to
//! the KubeEye `customized` view of the same results, worked out by hand.
//! Real records still need to be collected as fixtures; see the design doc.

use report_document::{ReportBlock, ReportDocument, ReportText, TemplateRef};
use report_template::{
    context::{ContextInput, build},
    engine::{Engine, Limits, RenderInput},
    record::{ClusterResultDto, ObjectMeta, Scope, TaskDto, TaskSpec, TaskStatus},
    template::{BUILTIN_TEMPLATES, is_builtin_name, parse},
};
use serde_json::{Value, json};

fn sample(name: &str, labels: &[(&str, &str)], value: &str) -> Value {
    let mut pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    pairs.push(format!("\"value\"={value:?}"));
    pairs.sort();
    json!({ "name": name, "rule": format!("{name}_query"), "level": "warning", "assert": true,
            "result": format!("{{{}}}", pairs.join(", ")) })
}

fn host_result() -> Value {
    let mut prometheus = vec![
        sample("cluster_cpu_usage", &[], "2.5"),
        sample("cluster_cpu_total", &[], "8"),
        sample("cluster_memory_usage_wo_cache", &[], "8193200128"),
        sample("cluster_memory_total", &[], "16386400256"),
        sample("cluster_disk_size_usage", &[], "50000000000"),
        sample("cluster_disk_size_capacity", &[], "100000000000"),
        sample("cluster_pod_running_count", &[], "37"),
        sample("cluster_pod_quota", &[], "110"),
        sample("cluster_pod_cpu_requests_total", &[], "3.98765"),
        sample("cluster_pod_cpu_limits_total", &[], "6"),
        sample("cluster_pod_memory_requests_total", &[], "4294967296"),
        sample("cluster_pod_memory_limits_total", &[], "0"),
        sample("node_cpu_utilisation", &[("node", "n1")], "0.25"),
        sample("node_cpu_utilisation", &[("node", "n2")], "0.5321"),
        sample("node_memory_utilisation", &[("node", "n1")], "0.7"),
        sample("node_disk_size_utilisation", &[("node", "n1")], "0.1"),
        sample("node_load_15", &[("node", "n1")], "12.5"),
        sample(
            "filesystem_avail",
            &[("instance", "10.0.0.1:9100"), ("mountpoint", "/var")],
            "0.08",
        ),
        sample("apiserver_request_rate", &[], "123.456"),
        sample("apiserver_request_latencies", &[], "0.0123"),
        sample("cluster_cpu_usage_ratio", &[], "0.9512"),
        sample("node_memory_usage_ratio", &[("node", "n2")], "0.88"),
        sample("nodes_total", &[], "3"),
        sample("nodes_not_ready", &[], "1"),
    ];
    let mut raw = sample("custom_rule", &[("job", "x")], "0");
    raw["rule"] = json!("up == 0");
    raw["rawDataEnabled"] = json!(true);
    prometheus.push(raw);
    json!({
        "spec": {
            "inspectRuleTotal": { "promQL": 25, "component": 2 },
            "prometheusResult": prometheus,
            "componentResult": [
                { "name": "coredns", "assert": false },
                { "name": "ks-apiserver", "assert": true, "level": "danger" }
            ]
        }
    })
}

/// Templates deployed as platform templates rather than compiled in.
const DEPLOYED_TEMPLATES: [(&str, &str); 1] = [(
    "customized",
    include_str!("../../../deploy/templates/customized.yaml"),
)];

fn render(name: &str, scope: Scope) -> ReportDocument {
    let builtin = is_builtin_name(name);
    let source = BUILTIN_TEMPLATES
        .iter()
        .chain(&DEPLOYED_TEMPLATES)
        .find(|(shipped, _)| *shipped == name)
        .unwrap()
        .1;
    let template = parse(source, 1 << 20).unwrap();
    let engine = Engine::new(Limits::default());
    assert!(engine.validate(&template).is_empty());
    let task = TaskDto {
        metadata: ObjectMeta {
            name: "task-1".into(),
            ..Default::default()
        },
        spec: Some(TaskSpec {
            plan: Some("plan-1".into()),
        }),
        status: Some(TaskStatus {
            phase: Some("Succeeded".into()),
            start_time: Some("2026-11-30T20:30:00Z".into()),
            completion_time: Some("2026-11-30T20:31:00Z".into()),
        }),
    };
    let results = vec![
        ClusterResultDto {
            cluster: "host".into(),
            result: Some(host_result()),
            ..Default::default()
        },
        ClusterResultDto {
            cluster: "edge".into(),
            error: Some("timeout".into()),
            ..Default::default()
        },
    ];
    let context = build(ContextInput {
        lang: "zh",
        timezone: "+08:00",
        scope,
        task: &task,
        plan: None,
        results: &results,
    });
    engine.render(RenderInput {
        template: &template,
        template_ref: TemplateRef {
            name: name.into(),
            builtin,
            scope: if builtin {
                report_document::TemplateScope::Builtin
            } else {
                report_document::TemplateScope::Platform
            },
        },
        context: &context,
        notices: Vec::new(),
    })
}

/// Tables of a document in order, with their titles and cells as text;
/// alerts read `!text`.
fn tables(blocks: &[ReportBlock], out: &mut Vec<(Option<String>, Vec<Vec<String>>)>) {
    for block in blocks {
        match block {
            ReportBlock::Table { table, .. } => out.push((
                table.title.clone(),
                table
                    .rows
                    .iter()
                    .map(|row| row.iter().map(cell).collect())
                    .collect(),
            )),
            ReportBlock::Section { blocks, .. } => tables(blocks, out),
            ReportBlock::Error { message, path } => panic!("{path}: {message}"),
            _ => {}
        }
    }
}

fn cell(text: &ReportText) -> String {
    match text {
        ReportText::Plain(text) => text.clone(),
        ReportText::Alert { alert } => format!("!{alert}"),
    }
}

fn rows(values: &[&[&str]]) -> Vec<Vec<String>> {
    values
        .iter()
        .map(|row| row.iter().map(|cell| (*cell).to_owned()).collect())
        .collect()
}

#[test]
fn customized_reads_as_the_extension_dashboard() {
    let document = render("customized", Scope::Platform);
    assert_eq!(document.title, "巡检报告");
    assert_eq!(document.subtitles, ["巡检日期：2026-12-01"]);
    assert_eq!(document.failed_clusters, ["edge"]);

    let ReportBlock::Lines { lines, .. } = &document.blocks[0] else {
        panic!("expected the summary lines");
    };
    let lines: Vec<Vec<String>> = lines
        .iter()
        .map(|line| line.iter().map(cell).collect())
        .collect();
    assert_eq!(
        lines,
        rows(&[
            &["集群 host: ", "!异常"],
            &["集群 CPU 最高使用率: 53.21% (host, n2)"],
            &["集群内存最高使用率: 70.00% (host, n1)"],
            &["集群存储最高使用率: 10.00% (host, n1)"],
        ])
    );

    let mut found = Vec::new();
    tables(&document.blocks, &mut found);
    let expected: Vec<(Option<&str>, Vec<Vec<String>>)> = vec![
        (
            None,
            rows(&[&[
                "host", "31.25%", "50.00%", "50.00%", "53.21%", "70.00%", "10.00%",
            ]]),
        ),
        (
            Some("host 集群资源使用量"),
            rows(&[
                &[
                    "cpu",
                    "8 Core",
                    "2.5 Core",
                    "3.988 Core",
                    "6 Core",
                    "31.25%",
                ],
                &["disk", "93.132 Gi", "46.566 Gi", "-", "-", "50.00%"],
                &["memory", "15.261 Gi", "7.631 Gi", "4 Gi", "0", "50.00%"],
                &["pod", "110", "37", "-", "-", "33.64%"],
            ]),
        ),
        (
            Some("host 集群概览"),
            rows(&[
                &["组件健康状态", "1"],
                &["文件系统可用空间", "1"],
                &["平均 15 分钟负载", "1"],
            ]),
        ),
        (
            Some("各集群 etcd 备份状态"),
            rows(&[&["host", "全部节点", "正常"]]),
        ),
        (
            Some("集群 API Server 状态"),
            rows(&[&["host", "123.46", "12.30"]]),
        ),
        (
            Some("集群节点就绪状态信息"),
            rows(&[&["host", "3", "0", "0", "1"]]),
        ),
        (
            Some("host 集群组件状态信息"),
            rows(&[&["coredns", "正常"], &["ks-apiserver", "!异常"]]),
        ),
        (
            Some("集群文件系统可用空间检测"),
            rows(&[&["host", "10.0.0.1:9100", "/var", "8.00%"]]),
        ),
        (Some("集群文件系统只读空间检测"), vec![]),
        (
            Some("集群资源最高用量"),
            rows(&[
                &["host", "CPU", "n2", "53.21%"],
                &["host", "DISK", "n1", "10.00%"],
                &["host", "MEMORY", "n1", "70.00%"],
            ]),
        ),
        (
            Some("host 集群 15 分钟负载"),
            rows(&[&["host", "n1", "12.5"]]),
        ),
        (
            Some("CPU、内存和 Pod 资源分配率过高的集群"),
            rows(&[&["host", "CPU", "95.12%"]]),
        ),
        (
            Some("资源分配率过高的节点"),
            rows(&[&["n2", "host", "MEMORY", "88%"]]),
        ),
        (
            None,
            rows(&[&["custom_rule", "up == 0", "{\"job\"=\"x\", \"value\"=\"0\"}"]]),
        ),
    ];
    let found: Vec<(Option<&str>, Vec<Vec<String>>)> = found
        .iter()
        .map(|(title, rows)| (title.as_deref(), rows.clone()))
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn generic_lists_issues_by_type() {
    let document = render("generic", Scope::Cluster);
    assert_eq!(document.subtitles, ["巡检日期：2026-12-01", "共 2 个集群"]);
    let ReportBlock::Section { title, cluster, .. } = &document.blocks[0] else {
        panic!("expected a cluster section");
    };
    assert_eq!(
        (title.as_deref(), cluster.as_deref()),
        (Some("host 集群"), Some("host"))
    );
    // The failed cluster has no section.
    assert_eq!(document.blocks.len(), 1);

    let mut found = Vec::new();
    tables(&document.blocks, &mut found);
    assert_eq!(found[0].0.as_deref(), Some("巡检概览"));
    assert_eq!(
        found[0].1,
        rows(&[&["系统组件", "2", "1"], &["Prometheus 指标", "25", "25"]])
    );
    assert_eq!(found[1].0.as_deref(), Some("Prometheus 指标 (25)"));
    assert_eq!(found[2].0.as_deref(), Some("系统组件 (1)"));
    assert_eq!(found[2].1, rows(&[&["ks-apiserver", "danger"]]));

    let platform = render("generic", Scope::Platform);
    assert_eq!(platform.subtitles, ["巡检日期：2026-12-01"]);
    let ReportBlock::Section { title, blocks, .. } = &platform.blocks[0] else {
        panic!("expected a section");
    };
    assert_eq!(title, &None);
    assert!(matches!(&blocks[0], ReportBlock::Table { level: 1, .. }));
}

#[test]
fn the_example_template_loads_and_renders() {
    let object: report_template::template::crd::ReportTemplate =
        serde_yaml::from_str(include_str!("../../../examples/report-template.yaml")).unwrap();
    assert_eq!(
        report_template::template::crd::Scope::of_object(object.metadata.name.as_deref().unwrap()),
        Some((report_template::template::crd::Scope::Platform, "node-load"))
    );
    let template = parse(&object.spec.source, 1 << 20).unwrap();
    let engine = Engine::new(Limits::default());
    assert!(
        engine.validate(&template).is_empty(),
        "{:?}",
        engine.validate(&template)
    );
}
