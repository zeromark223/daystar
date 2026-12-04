# syntax=docker/dockerfile:1
# Daystar: the web client (built with Node) and the game server (Rust).
#   docker build -t daystar .
#   docker run -p 3000:3000 -e ROOM_SECRET=... -e HEALTH_TOKEN=... daystar

FROM node:24-alpine AS client
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts
COPY client client
COPY shared shared
RUN npm run build

FROM rust:1-slim-bookworm AS server
WORKDIR /src
# The whole workspace: cargo reads every member's manifest.
COPY Cargo.toml Cargo.lock ./
COPY server-rs server-rs
COPY tools/loadtest tools/loadtest
COPY tools/loadtest-web/templates.json tools/loadtest-web/templates.json
# Cache mounts keep the registry and compiled dependencies between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p daystar && cp target/release/daystar /daystar

FROM debian:bookworm-slim
WORKDIR /app
# RS_THREADS=0 uses every core the container gets.
ENV PORT=3000 \
    HOST=0.0.0.0 \
    RS_THREADS=0 \
    CLIENT_DIR=/app/client/dist
COPY --from=server /daystar /app/daystar
COPY --from=client /app/client/dist /app/client/dist
USER 65534
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=3s CMD ["/app/daystar", "healthcheck"]
CMD ["/app/daystar"]
