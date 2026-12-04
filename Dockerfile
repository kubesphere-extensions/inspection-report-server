# Targets:
#   production (default): distroless, no shell.
#   debug: Debian slim with a shell, the same binary and fonts.
# Everything is Debian 13 (trixie), so the binary's glibc matches at runtime.
ARG RUST_VERSION=1.100

FROM rust:${RUST_VERSION}-trixie AS chef
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Builds only the dependencies, cached until Cargo.toml or Cargo.lock changes.
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked --bin inspection-report-server

FROM debian:trixie-slim AS debug
# CJK fonts for Chinese reports; Typst's own fonts are embedded in the binary.
# Reports set body text in serif regular and headings and strong text in sans
# (src/pdf.rs), so serif bold is never used; dropping it saves 27 MB.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates fonts-noto-cjk \
    && rm /usr/share/fonts/opentype/noto/NotoSerifCJK-Bold.ttc \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/inspection-report-server /usr/local/bin/
# The same user as distroless's nonroot.
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/inspection-report-server"]

FROM gcr.io/distroless/cc-debian13:nonroot AS production
# Distroless has no package manager, so take the fonts from the debug stage.
COPY --from=debug /usr/share/fonts/ /usr/share/fonts/
COPY --from=builder /app/target/release/inspection-report-server /usr/local/bin/
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/inspection-report-server"]
