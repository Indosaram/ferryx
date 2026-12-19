# Build context is the crates/ferryx-rd workspace, so the relay builds against the
# committed workspace manifest and Cargo.lock with no prepared files:
#   docker build -f ferryx-rd-relay/Dockerfile .          (run in crates/ferryx-rd)
#   fly deploy . --config ferryx-rd-relay/fly.toml --dockerfile ferryx-rd-relay/Dockerfile
FROM rust:1-bookworm AS build
WORKDIR /ws
COPY . .
RUN cargo build --release --locked -p ferryx-rd-relay

FROM debian:bookworm-slim
COPY --from=build /ws/target/release/ferryx-rd-relay /usr/local/bin/ferryx-rd-relay
ENV RELAY_BIND=0.0.0.0:8080
EXPOSE 8080
CMD ["ferryx-rd-relay"]
