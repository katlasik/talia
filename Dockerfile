FROM node:22-slim AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY content /src/content
COPY web ./
RUN npx astro build

FROM rust:1.92-slim-bookworm AS api
RUN apt-get update && apt-get install -y --no-install-recommends cmake g++ make && rm -rf /var/lib/apt/lists/*
WORKDIR /src/api
COPY content /src/content
COPY api ./
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=api /src/api/target/release/talia-api /usr/local/bin/
COPY --from=web /src/web/dist /srv/web
ENV WEB_DIR=/srv/web LISTEN=0.0.0.0:8080
USER nobody
EXPOSE 8080
CMD ["talia-api"]
