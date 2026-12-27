# Two images: `api` for Cloud Run (Firebase Hosting serves the site) and `full`, the default, with the site included.
FROM node:22-slim AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY content /src/content
COPY web ./
RUN npx astro build

FROM rust:1.92-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake g++ make && rm -rf /var/lib/apt/lists/*
WORKDIR /src/api
COPY content /src/content
COPY api ./
# The caches keep compiled libraries between builds on one machine.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/api/target \
    cargo build --release --locked && cp target/release/talia-api /usr/local/bin/

FROM debian:bookworm-slim AS api
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/talia-api /usr/local/bin/
ENV LISTEN=0.0.0.0:8080
USER nobody
EXPOSE 8080
CMD ["talia-api"]

FROM api AS full
COPY --from=web /src/web/dist /srv/web
ENV WEB_DIR=/srv/web
