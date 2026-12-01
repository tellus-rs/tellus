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

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
COPY --from=builder /out/node /usr/local/bin/node
COPY --from=builder /out/verifier /usr/local/bin/verifier
COPY --from=builder /out/config /opt/tellus-cluster-demo/config
WORKDIR /opt/tellus-cluster-demo
CMD ["node"]
