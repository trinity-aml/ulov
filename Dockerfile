# docker build -t ulov .
#
# С SOURCE=prebuilt берёт бинарники, которые build-all.sh оставил в dist/: так
# собирает релиз.
ARG SOURCE=build

FROM docker.io/library/rust:1.100.1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang cmake
WORKDIR /src
COPY . .
ARG VERSION=dev
ARG GIT_SHA=unknown
RUN ULOV_VERSION="$VERSION" ULOV_GIT_SHA="$GIT_SHA" \
        cargo build --release --locked -p ulov-server --bin ulov \
    && install -D target/release/ulov /out/ulov

FROM scratch AS prebuilt
ARG TARGETARCH
COPY dist/ulov-linux-${TARGETARCH} /out/ulov

FROM ${SOURCE} AS binary

# Служба браузера для трекеров за Cloudflare: Ulov запускает её сам.
FROM docker.io/library/debian:trixie-slim AS flare
ARG TARGETARCH
ARG FLARE_VERSION=1.0.2
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl
RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) sum=86a1aa6023de9f004cee33d3138d2e9c2a1730fe9c05477e19aa4d7709d81139 ;; \
        arm64) sum=d33ce6bc74d4f99cd63ca6c8afbb41c3308fca6a3e4449c7e91f702b1cb59677 ;; \
        *) echo "нет сборки для $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /flaresolverr-rust "https://github.com/trinity-aml/flaresolverr-rust/releases/download/${FLARE_VERSION}/flaresolverr-linux-${TARGETARCH}"; \
    echo "$sum  /flaresolverr-rust" | sha256sum -c -

FROM docker.io/library/debian:trixie-slim
LABEL org.opencontainers.image.source="https://github.com/trinity-aml/ulov" \
      org.opencontainers.image.description="Torrent aggregator with Jackett and Torznab APIs" \
      org.opencontainers.image.licenses="GPL-3.0-only"
# Библиотеки — для CloakBrowser (Chromium), который Ulov скачивает в /data/.cache.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl fonts-liberation tini tzdata xvfb \
        libasound2t64 libatk-bridge2.0-0t64 libatk1.0-0t64 libatspi2.0-0t64 \
        libcairo2 libcups2t64 libdbus-1-3 libdrm2 libexpat1 libgbm1 \
        libglib2.0-0t64 libgtk-3-0t64 libnspr4 libnss3 libpango-1.0-0 \
        libudev1 libx11-6 libxcb1 libxcomposite1 libxdamage1 libxext6 \
        libxfixes3 libxkbcommon0 libxrandr2 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --home-dir /data --uid 1000 ulov \
    && install -d -o ulov -g ulov /data
COPY LICENSE crontab init.yaml.example /usr/share/doc/ulov/
COPY --from=flare --chmod=755 /flaresolverr-rust /usr/local/bin/flaresolverr-rust
COPY --from=binary --chmod=755 /out/ulov /usr/local/bin/ulov
# Профили браузера иначе попали бы в /dev/shm, а там в контейнере только 64 МБ.
ENV HOME=/data TZ=Europe/Moscow FLARESOLVERR_TMPDIR=/tmp
USER ulov
# init.yaml, crontab и Data/.
WORKDIR /data
VOLUME /data
EXPOSE 9117
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD curl -fsS -o /dev/null http://127.0.0.1:9117/health
# Chrome оставляет процессы, которые подбирает только init.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/ulov"]
