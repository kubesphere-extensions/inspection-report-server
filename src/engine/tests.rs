use serde_json::json;

use super::*;
use crate::{
    context::{ContextInput, build},
    nexus::{ClusterResultDto, ObjectMeta, Scope, ScopeParams, TaskDto, TaskSpec, TaskStatus},
    template::parse,
};

fn context(scope: Scope) -> DataContext {
    let task = TaskDto {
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
            start_time: Some("2026-11-30T20:30:00Z".into()),
            completion_time: None,
        }),
    };
    let results = vec![
        ClusterResultDto {
            cluster: "host".into(),
            result: Some(json!({
                "spec": {
                    "inspectRuleTotal": { "promQL": 1, "sysctl": 2 },
                    "prometheusResult": [
                        { "name": "load", "assert": true, "level": "warning", "result": "{\"node\"=\"n1\", \"value\"=\"12.5\"}" },
                        { "name": "load", "assert": true, "level": "warning", "result": "{\"node\"=\"n2\", \"value\"=\"0.5\"}" }
                    ],
                    "sysctlResult": [ { "name": "vm.swappiness", "nodeName": "n1", "value": "60", "assert": true } ]
                }
            })),
            ..Default::default()
        },
        ClusterResultDto {
            cluster: "edge".into(),
            error: Some("timeout".into()),
            ..Default::default()
        },
    ];
    let scope = ScopeParams {
        scope,
        ..Default::default()
    };
    build(ContextInput {
        lang: "zh",
        timezone: "+08:00",
        scope: &scope,
        task: &task,
        plan: None,
        results: &results,
    })
}

fn render(engine: &Engine, source: &str, context: &DataContext) -> ReportDocument {
    let template = parse(source, 1 << 20).unwrap();
    let issues = engine.validate(&template);
    assert!(issues.is_empty(), "{issues:?}");
    engine.render(RenderInput {
        template: &template,
        template_ref: TemplateRef {
            name: "test".into(),
            builtin: false,
        },
        context,
        notices: Vec::new(),
    })
}

const TEMPLATE: &str = r#"
schemaVersion: 1
defaultLanguage: en
messages:
  zh: { title: "报告 {name}", loadTitle: 负载 }
  en: { title: "Report {name}", loadTitle: Load, extra: Extra }
vars:
  healthy: "clusters | rejectattr('error') | list"
title: "{{ t('title', name=task.name) }}"
subtitles:
  - "{{ task.startTime | datetime('%Y-%m-%d') }}"
  - "{{ '' }}"
blocks:
  - kind: section
    forEach: cluster in healthy
    title: "{{ cluster.name }}"
    cluster: "{{ cluster.name }}"
    level: "1"
    blocks:
      - kind: table
        level: 2
        title: "{{ t('loadTitle') }} / {{ t('extra') }} / {{ t('missing', default='fallback') }}"
        rows: "samples(cluster, 'load') | sort(attribute='value', reverse=true)"
        columns:
          - { title: Node, value: "{{ row.labels.node }}" }
          - { title: Value, value: "{{ row.value }}", alert: "row.value > 10" }
  - kind: table
    title: All
    forEach: cluster in healthy
    rows: "samples(cluster, 'load')"
    limit: 1
    vars:
      double: "row.value * 2"
    columns:
      - { title: Double, value: "{{ double }}" }
  - kind: heading
    when: "false"
    text: hidden
  - kind: lines
    lines:
      - forEach: c in clusters
        when: "c.error"
        parts:
          - text: "{{ c.name }}: "
          - { text: failed, alert: "true" }
  - kind: descriptions
    items:
      - { label: Clusters, value: "{{ clusters | length }}" }
      - { label: Findings, value: "{{ findings | length }}", alert: "findings | length > 0" }
"#;

#[test]
fn renders_a_template() {
    let engine = Engine::new(Limits::default());
    let document = render(&engine, TEMPLATE, &context(Scope::Platform));

    assert_eq!(document.title, "报告 task-1");
    // Times read in the report's time zone; empty subtitles are left out.
    assert_eq!(document.subtitles, ["2026-12-01"]);
    assert_eq!(document.failed_clusters, ["edge"]);

    let ReportBlock::Section {
        title,
        cluster,
        blocks,
        level,
        ..
    } = &document.blocks[0]
    else {
        panic!("expected a section: {:?}", document.blocks[0]);
    };
    assert_eq!(
        (title.as_deref(), cluster.as_deref(), *level),
        (Some("host"), Some("host"), 1)
    );
    let ReportBlock::Table { table, level, .. } = &blocks[0] else {
        panic!("expected a table");
    };
    assert_eq!(*level, 2);
    // A message missing in zh falls back to the default language.
    assert_eq!(table.title.as_deref(), Some("负载 / Extra / fallback"));
    assert_eq!(
        table.rows,
        vec![
            vec![
                "n1".into(),
                ReportText::Alert {
                    alert: "12.5".into()
                }
            ],
            vec!["n2".into(), "0.5".into()],
        ]
    );

    let ReportBlock::Table { table, .. } = &document.blocks[1] else {
        panic!("expected a table");
    };
    assert_eq!(table.rows, vec![vec![ReportText::from("25")]]);
    assert_eq!(table.empty_text, "暂无数据");

    let ReportBlock::Lines { lines, .. } = &document.blocks[2] else {
        panic!("expected lines: {:?}", document.blocks[2]);
    };
    assert_eq!(
        lines,
        &vec![vec![
            "edge: ".into(),
            ReportText::Alert {
                alert: "failed".into()
            }
        ]]
    );

    let ReportBlock::Descriptions { items, .. } = &document.blocks[3] else {
        panic!("expected descriptions");
    };
    assert_eq!(items[0].value, "2".into());
    assert_eq!(items[1].value, ReportText::Alert { alert: "3".into() });
}

#[test]
fn isolates_failing_blocks() {
    let engine = Engine::new(Limits::default());
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: Report
blocks:
  - kind: table
    rows: "clusters | no_such_filter"
    columns: [ { title: A, value: x } ]
  - kind: heading
    text: "{{ missing.deeply.nested }}after"
  - kind: table
    rows: "42"
    columns: [ { title: A, value: x } ]
"#,
        &context(Scope::Platform),
    );
    assert!(matches!(&document.blocks[0], ReportBlock::Error { path, .. } if path == "blocks[0]"));
    // Reading a missing field is empty, not an error.
    assert!(matches!(&document.blocks[1], ReportBlock::Heading { text, .. } if text == "after"));
    assert!(
        matches!(&document.blocks[2], ReportBlock::Error { message, .. } if message.contains("not a list")),
        "{:?}",
        document.blocks[2]
    );
}

#[test]
fn enforces_limits() {
    let engine = Engine::new(Limits {
        max_rows: 2,
        max_blocks: 3,
        ..Limits::default()
    });
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: Report
blocks:
  - kind: table
    rows: "range(5)"
    columns: [ { title: A, value: "{{ row }}" } ]
  - kind: section
    forEach: i in range(2)
    blocks:
      - { kind: heading, text: "{{ i }}" }
  - { kind: heading, text: never }
"#,
        &context(Scope::Platform),
    );
    assert!(
        matches!(&document.blocks[0], ReportBlock::Error { message, .. } if message.contains("more than 2"))
    );
    // The table's error, the first section and its heading fit; the error
    // marks where the report stops, at the second section.
    assert_eq!(count_blocks(&document.blocks), 2, "{:?}", document.blocks);
    assert!(
        errors(&document.blocks)
            .iter()
            .any(|message| message.contains("more than 3 blocks")),
        "{:?}",
        document.blocks
    );
    assert!(!format!("{:?}", document.blocks).contains("never"));

    let fuel = Engine::new(Limits {
        fuel: 50,
        ..Limits::default()
    });
    let document = render(
        &fuel,
        "schemaVersion: 1\ndefaultLanguage: en\ntitle: R\nblocks:\n  - { kind: heading, text: \"{% for i in range(1000) %}{{ i }}{% endfor %}\" }\n",
        &context(Scope::Platform),
    );
    assert!(
        matches!(&document.blocks[0], ReportBlock::Error { message, .. } if message.contains("fuel"))
    );
}

#[test]
fn reports_template_problems() {
    let engine = Engine::new(Limits::default());
    let template = parse(
        r#"
schemaVersion: 2
defaultLanguage: ""
title: "{{ unclosed"
pdf: { paper: "A4!", primaryColor: red, logo: "http://example.com/logo.png" }
vars: { "1bad": "1 +" }
blocks:
  - kind: table
    level: 3
    forEach: clusters
    rows: "clusters |"
    as: "not a name"
    columns: []
"#,
        1 << 20,
    )
    .unwrap();
    let paths: Vec<String> = engine
        .validate(&template)
        .into_iter()
        .map(|issue| issue.path)
        .collect();
    for expected in [
        "schemaVersion",
        "defaultLanguage",
        "title",
        "pdf.paper",
        "pdf.primaryColor",
        "pdf.logo",
        "vars.1bad",
        "blocks[0].level",
        "blocks[0].forEach",
        "blocks[0].rows",
        "blocks[0].as",
        "blocks[0].columns",
    ] {
        assert!(
            paths.iter().any(|path| path == expected),
            "missing {expected} in {paths:?}"
        );
    }
}

#[test]
fn renders_the_built_in_templates() {
    let engine = Engine::new(Limits::default());
    for (name, source) in crate::template::BUILTIN_TEMPLATES {
        for scope in [Scope::Platform, Scope::Cluster] {
            let document = render(&engine, source, &context(scope));
            let errors: Vec<_> = document
                .blocks
                .iter()
                .filter(|block| block.has_error())
                .collect();
            assert!(errors.is_empty(), "{name}: {errors:?}");
            assert!(
                document.notices.is_empty(),
                "{name}: {:?}",
                document.notices
            );
        }
    }
}

/// Blocks of a document, counting the blocks of sections; errors do not count.
fn count_blocks(blocks: &[ReportBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ReportBlock::Section { blocks, .. } => 1 + count_blocks(blocks),
            ReportBlock::Error { .. } => 0,
            _ => 1,
        })
        .sum()
}

fn errors(blocks: &[ReportBlock]) -> Vec<String> {
    let mut out = Vec::new();
    for block in blocks {
        match block {
            ReportBlock::Error { message, .. } => out.push(message.clone()),
            ReportBlock::Section { blocks, .. } => out.extend(errors(blocks)),
            _ => {}
        }
    }
    out
}

#[test]
fn counts_each_block_once() {
    // Three sections of two headings are nine blocks, within a limit of ten.
    let engine = Engine::new(Limits {
        max_blocks: 10,
        ..Limits::default()
    });
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: Report
blocks:
  - kind: section
    forEach: i in range(3)
    blocks:
      - kind: section
        blocks:
          - { kind: heading, text: "{{ i }}" }
"#,
        &context(Scope::Platform),
    );
    assert!(errors(&document.blocks).is_empty(), "{:?}", document.blocks);
    assert_eq!(count_blocks(&document.blocks), 9);
}

#[test]
fn stops_expanding_at_the_block_limit() {
    let engine = Engine::new(Limits {
        max_blocks: 10,
        ..Limits::default()
    });
    let document = render(
        &engine,
        "schemaVersion: 1\ndefaultLanguage: en\ntitle: R\nblocks:\n  - { kind: section, forEach: i in range(5000), blocks: [] }\n",
        &context(Scope::Platform),
    );
    assert_eq!(count_blocks(&document.blocks), 10);
    assert!(errors(&document.blocks)[0].contains("more than 10 blocks"));
}

#[test]
fn stops_a_table_at_the_deadline() {
    let engine = Engine::new(Limits {
        timeout: std::time::Duration::from_millis(50),
        ..Limits::default()
    });
    let started = std::time::Instant::now();
    // Without the deadline, every row loops 2,000 times: seconds in all.
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: Report
blocks:
  - kind: table
    rows: "range(5000)"
    columns:
      - { title: A, value: "{% for i in range(2000) %}{% endfor %}{{ row }}" }
  - { kind: heading, text: after }
"#,
        &context(Scope::Platform),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    // The table itself stops; checking only between blocks would finish it.
    assert_eq!(document.blocks.len(), 1, "{:?}", document.blocks);
    assert!(document.timed_out());
    assert!(
        matches!(&document.blocks[0], ReportBlock::Error { message, path } if message.contains("took too long") && path == "blocks[0]"),
        "{:?}",
        document.blocks
    );
}

#[test]
fn checks_paper_names_with_typst() {
    let engine = Engine::new(Limits::default());
    let issues = |paper: &str| {
        let template = parse(
            &format!("schemaVersion: 1\ndefaultLanguage: en\ntitle: R\npdf: {{ paper: {paper} }}\nblocks: []\n"),
            1 << 20,
        )
        .unwrap();
        engine.validate(&template)
    };
    assert!(issues("us-letter").is_empty());
    assert!(issues("A4").is_empty());
    assert_eq!(issues("letter")[0].path, "pdf.paper");
}

#[test]
fn counts_error_blocks_toward_the_limit() {
    let engine = Engine::new(Limits {
        max_blocks: 3,
        ..Limits::default()
    });
    let blocks = "  - { kind: heading, text: \"{{ 1 + 'a' }}\" }\n".repeat(10);
    let document = render(
        &engine,
        &format!("schemaVersion: 1\ndefaultLanguage: en\ntitle: R\nblocks:\n{blocks}"),
        &context(Scope::Platform),
    );
    // Three failing blocks, then the mark of the limit.
    assert_eq!(document.blocks.len(), 4, "{:?}", document.blocks);
    assert!(errors(&document.blocks)[3].contains("more than 3 blocks"));
}

#[test]
fn reads_table_rows_up_to_the_limit() {
    let engine = Engine::new(Limits {
        max_rows: 3,
        ..Limits::default()
    });
    // The first list is longer than max_rows, and the second one would fail
    // the same way if the table read it after reaching its limit.
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: R
blocks:
  - kind: table
    forEach: i in range(2)
    rows: "range(10)"
    limit: 2
    columns: [ { title: A, value: "{{ i }}-{{ row }}" } ]
"#,
        &context(Scope::Platform),
    );
    let ReportBlock::Table { table, .. } = &document.blocks[0] else {
        panic!("{:?}", document.blocks);
    };
    let cells: Vec<_> = table.rows.iter().map(|row| row[0].clone()).collect();
    assert_eq!(
        cells,
        [
            ReportText::Plain("0-0".into()),
            ReportText::Plain("0-1".into())
        ]
    );
}

#[test]
fn checks_the_deadline_on_every_expression() {
    let engine = Engine::new(Limits {
        timeout: std::time::Duration::from_millis(50),
        ..Limits::default()
    });
    let started = std::time::Instant::now();
    // Every item reads an empty list slowly, so no row checks the deadline.
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: R
blocks:
  - kind: table
    forEach: i in range(5000)
    rows: "range(1, 50000) | reject | list"
    columns: [ { title: A, value: "{{ row }}" } ]
"#,
        &context(Scope::Platform),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(errors(&document.blocks)[0].contains("took too long"));
}

#[test]
fn stops_at_a_deadline_passed_in_vars() {
    let engine = Engine::new(Limits {
        timeout: std::time::Duration::from_millis(50),
        ..Limits::default()
    });
    // The deadline passes while `a` is read, so `b` finds it first.
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: R
blocks:
  - kind: section
    forEach: i in range(5000)
    vars: { a: "range(1, 50000) | reject | list", b: "1" }
    blocks: []
  - { kind: heading, text: after }
"#,
        &context(Scope::Platform),
    );
    let errors = errors(&document.blocks);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("took too long"), "{errors:?}");
    assert!(document.timed_out());
}

#[test]
fn writes_paper_names_as_typst_reads_them() {
    let engine = Engine::new(Limits::default());
    let document = render(
        &engine,
        "schemaVersion: 1\ndefaultLanguage: en\ntitle: R\npdf: { paper: A4 }\nblocks: []\n",
        &context(Scope::Platform),
    );
    assert_eq!(document.pdf.paper, "a4");
}

/// A 1 by 1 PNG, in base64.
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
/// A 5000 by 1 PNG: small to send, wider than a logo may be.
const PNG_5000X1: &str = "iVBORw0KGgoAAAANSUhEUgAAE4gAAAABCAAAAAAXehtUAAAAHElEQVR42u3BMQEAAADCoPVPbQo/oAAAAACAuwETiQABoJhm3QAAAABJRU5ErkJggg==";

#[test]
fn checks_that_the_logo_is_an_image() {
    use base64::Engine as _;
    let engine = Engine::new(Limits::default());
    let issues = |uri: String| {
        let template = parse(
            &format!("schemaVersion: 1\ndefaultLanguage: en\ntitle: R\npdf: {{ logo: \"{uri}\" }}\nblocks: []\n"),
            1 << 20,
        )
        .unwrap();
        engine.validate(&template)
    };
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    assert!(issues(format!("data:image/png;base64,{PNG_1X1}")).is_empty());

    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG_1X1)
        .unwrap();
    let truncated = issues(format!("data:image/png;base64,{}", encode(&png[..30])));
    assert_eq!(truncated[0].path, "pdf.logo", "{truncated:?}");
    let not_svg = issues(format!(
        "data:image/svg+xml;base64,{}",
        encode(b"<html>not an image</html>")
    ));
    assert_eq!(not_svg[0].path, "pdf.logo", "{not_svg:?}");
    assert!(
        issues(format!(
            "data:image/svg+xml;base64,{}",
            encode(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#)
        ))
        .is_empty()
    );
    let wide = issues(format!("data:image/png;base64,{PNG_5000X1}"));
    assert_eq!(wide[0].path, "pdf.logo", "{wide:?}");

    // Compressed SVG inflates without a bound: refused alone and embedded.
    // This one holds a valid 1 by 1 SVG.
    const GZIP: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xb3, 0x29, 0x2e, 0x4b, 0x57,
        0xa8, 0xc8, 0xcd, 0xc9, 0x2b, 0xb6, 0x55, 0xca, 0x28, 0x29, 0x29, 0xb0, 0xd2, 0xd7, 0x2f,
        0x2f, 0x2f, 0xd7, 0x2b, 0x37, 0xd6, 0xcb, 0x2f, 0x4a, 0xd7, 0x37, 0x32, 0x30, 0x30, 0xd0,
        0x07, 0xaa, 0x50, 0x52, 0x28, 0xcf, 0x4c, 0x29, 0xc9, 0xb0, 0x55, 0x32, 0x54, 0x52, 0xc8,
        0x48, 0xcd, 0x4c, 0xcf, 0x28, 0x01, 0x31, 0xf5, 0xed, 0x00, 0x5a, 0x16, 0xef, 0xdc, 0x3e,
        0x00, 0x00, 0x00,
    ];
    let svgz = issues(format!("data:image/svg+xml;base64,{}", encode(GZIP)));
    assert_eq!(svgz[0].path, "pdf.logo", "{svgz:?}");
    let embedded = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><image width="1" height="1" xlink:href="data:image/svg+xml;base64,{}"/></svg>"#,
        encode(GZIP)
    );
    let embedded = issues(format!(
        "data:image/svg+xml;base64,{}",
        encode(embedded.as_bytes())
    ));
    assert_eq!(embedded[0].path, "pdf.logo", "{embedded:?}");
}

#[test]
fn does_not_read_the_files_an_svg_names() {
    use base64::Engine as _;
    let path = std::env::temp_dir().join(format!("logo-{}.png", std::process::id()));
    std::fs::write(
        &path,
        base64::engine::general_purpose::STANDARD
            .decode(PNG_1X1)
            .unwrap(),
    )
    .unwrap();
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><image width="1" height="1" xlink:href="{}"/></svg>"#,
        path.display()
    );
    // usvg's own options would read the file in.
    let read = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
    let checked = parse_svg(svg.as_bytes());
    std::fs::remove_file(&path).unwrap();
    assert!(read.root().has_children());
    assert!(!checked.unwrap().root().has_children());
}

#[test]
fn counts_a_failed_section_once() {
    let engine = Engine::new(Limits {
        max_blocks: 2,
        ..Limits::default()
    });
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: R
blocks:
  - { kind: section, level: "3", blocks: [] }
  - { kind: heading, text: after }
"#,
        &context(Scope::Platform),
    );
    assert_eq!(document.blocks.len(), 2, "{:?}", document.blocks);
    assert!(
        matches!(&document.blocks[0], ReportBlock::Error { message, path } if message.contains("level") && path == "blocks[0]")
    );
    assert!(matches!(&document.blocks[1], ReportBlock::Heading { text, .. } if text == "after"));
}

#[test]
fn keeps_the_sections_that_render() {
    let engine = Engine::new(Limits::default());
    let document = render(
        &engine,
        r#"
schemaVersion: 1
defaultLanguage: en
title: R
blocks:
  - kind: section
    forEach: i in range(3)
    level: "3 if i == 1 else 1"
    title: "{{ i }}"
    blocks: []
"#,
        &context(Scope::Platform),
    );
    assert_eq!(document.blocks.len(), 3, "{:?}", document.blocks);
    assert!(
        matches!(&document.blocks[0], ReportBlock::Section { title: Some(title), .. } if title == "0")
    );
    assert!(
        matches!(&document.blocks[1], ReportBlock::Error { path, .. } if path == "blocks[0][1]"),
        "{:?}",
        document.blocks
    );
    assert!(
        matches!(&document.blocks[2], ReportBlock::Section { title: Some(title), .. } if title == "2")
    );
    assert!(!document.timed_out());
}

/// An SVG logo of 10 by 10 units holding `body`.
fn svg_logo(body: &str) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10">{body}</svg>"#
    )
}

fn embedded_image(mime: &str, base64: &str) -> String {
    format!(r#"<image width="10" height="10" xlink:href="data:{mime};base64,{base64}"/>"#)
}

/// A group whose filter covers `side` by `side` units, however small the
/// logo shows it.
fn filtered_region(side: u32) -> String {
    format!(
        r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="{side}" height="{side}"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g>"#
    )
}

#[test]
fn checks_the_images_an_svg_logo_embeds() {
    use base64::Engine as _;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let check = |body: String| parse_svg(svg_logo(&body).as_bytes()).map(drop);
    assert_eq!(check(embedded_image("image/png", PNG_1X1)), Ok(()));
    // The same PNG as text, which usvg tells by its bytes.
    assert_eq!(check(embedded_image("text/plain", PNG_1X1)), Ok(()));

    // krilla shows WebP too.
    let mut webp = Vec::new();
    image::RgbaImage::new(1, 1)
        .write_to(&mut Cursor::new(&mut webp), image::ImageFormat::WebP)
        .unwrap();
    assert_eq!(check(embedded_image("image/webp", &encode(&webp))), Ok(()));
    assert_eq!(check(embedded_image("text/plain", &encode(&webp))), Ok(()));

    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG_1X1)
        .unwrap();
    for refused in [
        embedded_image("image/png", PNG_5000X1),
        embedded_image("text/plain", PNG_5000X1),
        embedded_image("image/png", &encode(&png[..30])),
        embedded_image("image/webp", &encode(b"RIFF\0\0\0\0WEBPVP8 ")),
    ] {
        let error = check(refused.clone()).unwrap_err();
        assert!(error.contains("embeds"), "{refused}: {error}");
    }
}

#[test]
fn bounds_the_pixels_an_svg_logo_takes_to_export() {
    let check = |body: String| parse_svg(svg_logo(&body).as_bytes()).map(drop);
    // A shadow as small as the logo.
    assert_eq!(
        check(
            r#"<filter id="s"><feGaussianBlur stdDeviation="1"/></filter><g filter="url(#s)"><rect width="10" height="10"/></g>"#
                .to_owned()
        ),
        Ok(())
    );
    let error = check(filtered_region(10_000)).unwrap_err();
    assert!(error.contains("pixels"), "{error}");
    // The logo shows 10 units as 36pt, which krilla rasterizes at four
    // times: a region scaled down to show as small is cheap.
    assert_eq!(
        check(format!(
            r#"<g transform="scale(0.001)">{}</g>"#,
            filtered_region(10_000)
        )),
        Ok(())
    );

    // resvg rasterizes the filters nested in a filtered group at the scale
    // krilla chose, on top of the group's.
    let nested = format!(
        r#"<filter id="g" filterUnits="userSpaceOnUse" x="0" y="0" width="280" height="280"><feFlood flood-color="blue"/></filter><g filter="url(#g)">{}</g>"#,
        filtered_region(280)
    );
    let error = check(nested).unwrap_err();
    assert!(error.contains("pixels"), "{error}");

    // Images and filters share the budget: 280 units rasterize to 4032²
    // pixels, within it; a 1000 by 1000 image more is not.
    assert_eq!(check(filtered_region(280)), Ok(()));
    let mut png = Vec::new();
    image::GrayImage::new(1000, 1000)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let png = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(png)
    };
    assert_eq!(check(embedded_image("image/png", &png)), Ok(()));
    let error = check(filtered_region(280) + &embedded_image("image/png", &png)).unwrap_err();
    assert!(error.contains("pixels"), "{error}");
}

#[test]
fn counts_filters_in_masks_however_deep_they_nest() {
    // A 10 unit filtered region shows as 36pt and rasterizes to 144² pixels.
    // Within it, the third mask of a chain holds a 100 unit region, which
    // resvg would draw at 1440² pixels but bounds to 25 times the canvas.
    let svg = svg_logo(&format!(
        r#"<filter id="o" filterUnits="userSpaceOnUse" x="0" y="0" width="10" height="10"><feFlood flood-color="blue"/></filter><mask id="m3">{}</mask><mask id="m2" mask="url(#m3)"><rect width="10" height="10" fill="white"/></mask><mask id="m1" mask="url(#m2)"><rect width="10" height="10" fill="white"/></mask><g filter="url(#o)"><g mask="url(#m1)"><rect width="10" height="10"/></g></g>"#,
        filtered_region(100)
    ));
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
    let shown = crate::pdf::LOGO_HEIGHT / 10.0;
    let canvas = 144.0 * 144.0;
    assert_eq!(
        filter_pixels(tree.root(), usvg::Transform::from_scale(shown, shown)),
        canvas + RESVG_LAYER_AREA * canvas
    );
}

/// The width and height of each image a PDF holds, as its dictionaries
/// state them.
fn pdf_image_sizes(pdf: &[u8]) -> Vec<(u64, u64)> {
    let text = String::from_utf8_lossy(pdf);
    let number = |text: &str| -> u64 {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().unwrap()
    };
    let mut sizes: Vec<_> = text
        .split("/Width ")
        .skip(1)
        .map(|rest| (number(rest), number(rest.split("/Height ").nth(1).unwrap())))
        .collect();
    sizes.dedup();
    sizes
}

#[test]
fn bounds_filters_by_what_export_rasterizes() {
    use base64::Engine as _;
    let renderer = crate::pdf::PdfRenderer::new(&[], 1 << 20);
    let shown = crate::pdf::LOGO_HEIGHT / 10.0;
    for body in [
        filtered_region(100),
        // Shown smaller, rasterized smaller.
        format!(r#"<g transform="scale(0.001)">{}</g>"#, filtered_region(10_000)),
        // At most 5000 pixels a side.
        r#"<filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="10000" height="10"><feFlood flood-color="red"/></filter><g filter="url(#f)"><rect width="10" height="10"/></g>"#.to_owned(),
        // Isolated groups, masks and patterns draw into streams of their
        // own, which do not know how small the logo shows.
        format!(r#"<g transform="scale(0.1)"><g opacity="0.5">{}</g></g>"#, filtered_region(100)),
        format!(
            r#"<mask id="m"><g transform="scale(0.1)">{}</g></mask><g mask="url(#m)"><rect width="10" height="10"/></g>"#,
            filtered_region(100)
        ),
        format!(
            r#"<pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse">{}</pattern><rect width="10" height="10" fill="url(#p)"/>"#,
            filtered_region(100)
        ),
        r#"<filter id="s"><feGaussianBlur stdDeviation="1"/></filter><g filter="url(#s)"><rect width="10" height="10"/></g>"#.to_owned(),
    ] {
        let svg = svg_logo(&body);
        let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
        let estimate = filter_pixels(tree.root(), usvg::Transform::from_scale(shown, shown));
        let mut document = crate::pdf::tests::sample_document();
        document.pdf.cover = true;
        document.pdf.logo = Some(format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&svg)
        ));
        let pdf = renderer.render(&document, "report").unwrap();
        let sizes = pdf_image_sizes(&pdf);
        assert_eq!(sizes.len(), 1, "{body}: {sizes:?}");
        let (width, height) = sizes[0];
        assert_eq!(estimate, (width * height) as f64, "{body}: {width}x{height}");
    }
}
