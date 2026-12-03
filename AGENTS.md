# AGENTS.md

## Structure

- `src/context/`: normalizes KubeEye results into the data context templates read; `prometheus.rs` parses Go-quoted samples.
- `src/template/`: the template model (`mod.rs`), the built-in fallback template (`builtin/generic.yaml`), the registry with the ConfigMap watch (`registry.rs`) and the store the template write endpoints write ConfigMaps through (`store.rs`).
- `src/engine/`: evaluates templates with MiniJinja; `filters.rs` and `helpers.rs` hold template filters and functions, `format.rs` the JavaScript-compatible number formatting.
- `src/document.rs`: the `ReportDocument` contract; `src/pdf.rs` renders it to Typst and PDF.
- `src/server.rs`: HTTP API, which takes inspection records in request bodies, reads no inspection data itself and writes only template ConfigMaps; `src/record.rs`: the KubeEye objects the frontend submits (the input contract).
- `schemas/`: generated JSON Schemas; `docs/`: design and template guide; `deploy/`: kustomize manifests, including the report templates shipped as ConfigMaps (`templates/*.yaml`, such as `customized`), the Nexus `APIService`, entry `GlobalRole` and the `NetworkPolicy` that admits only Nexus.

## Rules

- Code comments in English; docs in Chinese. Commits use Conventional Commits in English with `Signed-off-by`.
- Built-in and deployed templates must stay expressible with the template language; add general functions or filters instead of report-specific code.
- Contract changes (`ReportDocument`, template format, data context, request bodies) bump the matching version when breaking, regenerate `schemas/` with `UPDATE_SCHEMAS=1 cargo test schemas_are_current`, and update `docs/`.
- Keep number formatting compatible with the console's former TypeScript output; `tests/report_templates.rs` pins it.
- Before handing off: `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
