# Two images from one build:
#   inspection-report-server, the template service:
#     production (default): distroless, no shell.
#     debug: Debian slim with a shell, the same binary.
#   report-pdf, the PDF renderer deployed with Nexus:
#     pdf: distroless with the CJK fonts, no shell.
#     pdf-debug: Debian slim with a shell, the same binary and fonts.
# Only the PDF renderer needs fonts; the template service sends documents
# to it. Everything is Debian 13 (trixie), so the binaries' glibc matches
# at runtime.
ARG RUST_VERSION=1.100

FROM rust:${RUST_VERSION}-trixie AS chef
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Builds only the dependencies, cached until a Cargo.toml or Cargo.lock
# changes.
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked --bin inspection-report-server --bin report-pdf

FROM debian:trixie-slim AS debug
COPY --from=builder /app/target/release/inspection-report-server /usr/local/bin/
# The same user as distroless's nonroot.
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/inspection-report-server"]

FROM debian:trixie-slim AS pdf-debug
# CJK fonts for Chinese reports; Typst's own fonts are embedded in the
# binary. Reports are set in sans throughout
# (crates/report-pdf/src/render.rs), so the serif collections are never
# used; dropping them saves 53 MB.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates fonts-noto-cjk \
    && rm /usr/share/fonts/opentype/noto/NotoSerifCJK-*.ttc \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/report-pdf /usr/local/bin/
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/report-pdf"]

FROM gcr.io/distroless/cc-debian13:nonroot AS pdf
# Distroless has no package manager, so take the fonts from pdf-debug.
COPY --from=pdf-debug /usr/share/fonts/ /usr/share/fonts/
COPY --from=builder /app/target/release/report-pdf /usr/local/bin/
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/report-pdf"]

FROM gcr.io/distroless/cc-debian13:nonroot AS production
COPY --from=builder /app/target/release/inspection-report-server /usr/local/bin/
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/inspection-report-server"]
