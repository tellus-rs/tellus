ARG RUST_VERSION
FROM rust:$RUST_VERSION-slim AS builder
WORKDIR /build
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --locked --release -p tellus-cluster-demo \
    && mkdir -p /out/config \
    && cp target/release/node target/release/verifier /out/ \
    && cp tellus-cluster-demo/config/*.yaml /out/config/

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
COPY --from=builder /out/node /usr/local/bin/node
COPY --from=builder /out/verifier /usr/local/bin/verifier
COPY --from=builder /out/config /opt/tellus-cluster-demo/config
WORKDIR /opt/tellus-cluster-demo
CMD ["node"]
