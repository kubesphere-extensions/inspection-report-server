# AGENTS.md

## Structure

A Cargo workspace of three crates, built into two images (see `CONTEXT.md` for the terms and `docs/adr/` for why it is split):

- `crates/report-document/`: the `ReportDocument` contract (`document.rs`), the body the template service sends the PDF renderer (`request.rs`), and the checks both services apply to a document's PDF options: logos (`logo.rs`) and paper names (`paper.rs`, kept in step with Typst by a test in `report-pdf`).
- `crates/report-pdf/`: the PDF renderer, deployed once with Nexus. `render.rs` turns a document into Typst and PDF; `server.rs` serves `POST /pdf`. It knows nothing of templates or inspections.
- `crates/report-template/`: the template service (binary and image `inspection-report-server`), bundled with each inspection service.
  - `src/context/`: normalizes KubeEye results into the data context templates read; `prometheus.rs` parses Go-quoted samples.
  - `src/template/`: the template model (`mod.rs`), the built-in fallback template (`builtin/generic.yaml`), the `ReportTemplate` and `ReportTemplateDefault` custom resources (`crd.rs`, which generates `deploy/crds/`), the registry with their watch (`registry.rs`) and the store the template write endpoints write them through (`store.rs`).
  - `src/engine/`: evaluates templates with MiniJinja; `filters.rs` and `helpers.rs` hold template filters and functions, `format.rs` the JavaScript-compatible number formatting.
  - `src/server.rs`: HTTP API on the platform route and, for cluster inspection, on each tenant's route, which takes inspection records in request bodies, reads no inspection data itself and writes only template objects; `src/record.rs`: the KubeEye objects the frontend submits (the input contract); `src/pdf.rs`: the client exports send documents to the PDF renderer through.
- `schemas/`: generated JSON Schemas; `docs/`: design, ADRs and template guide; `deploy/`: kustomize manifests of cluster inspection's template service (platform inspection's differs as `README.md` lists), including the CRDs (`crds/`, generated), the platform templates shipped with it (`templates.yaml` with sources in `templates/*.yaml`, such as `customized`), the Nexus `APIService`, the `RoleTemplate`s for tenant routes, which cluster inspection's `BuiltinRole`s aggregate, and the `NetworkPolicy` that admits only Nexus; `deploy/report-pdf/`: those of the PDF renderer, the reference for Nexus's chart.

## Rules

- Code comments in English; docs in Chinese. Commits use Conventional Commits in English with `Signed-off-by`.
- Built-in and deployed templates must stay expressible with the template language; add general functions or filters instead of report-specific code.
- Contract changes (`ReportDocument`, template format, data context, request bodies, the PDF renderer's request) bump the matching version when breaking, regenerate `schemas/` with `UPDATE_SCHEMAS=1 cargo test schemas_are_current`, and update `docs/`.
- The CRDs are never upgraded once Helm installs them (`crds/`): keep their schemas loose and add only optional fields; regenerate `deploy/crds/` with `UPDATE_SCHEMAS=1 cargo test crds_are_current`.
- The PDF renderer is released with Nexus, apart from the template service: it keeps accepting the previous `ReportDocument` version (`SUPPORTED_DOCUMENT_VERSIONS`), and a breaking document change ships in the renderer first.
- Keep number formatting compatible with the console's former TypeScript output; `crates/report-template/tests/report_templates.rs` pins it.
- Before handing off: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
