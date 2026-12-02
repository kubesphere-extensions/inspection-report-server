FROM lukemathwalker/cargo-chef:latest AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin inspection-report-server

FROM debian:stable-slim AS runtime
# CJK fonts for Chinese reports; Typst's own fonts are embedded in the binary.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates fonts-noto-cjk \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/inspection-report-server /usr/local/bin/
USER 65534
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/inspection-report-server"]
