# syntax=docker/dockerfile:1

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin crdl \
 && cp target/release/crdl /usr/local/bin/crdl

FROM debian:trixie-slim
# Crunchyroll typesets its ASS subtitles with Microsoft's Core Fonts (Arial,
# Trebuchet MS, Comic Sans MS, Times New Roman, ...). Installing them lets crdl
# attach the original fonts instead of look-alike fallbacks. This accepts the
# Microsoft Core Fonts EULA; build with --build-arg MS_CORE_FONTS=false to skip.
ARG MS_CORE_FONTS=true
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg ca-certificates tini \
 && if [ "$MS_CORE_FONTS" = "true" ]; then \
      sed -i 's/^Components: main$/Components: main contrib/' /etc/apt/sources.list.d/debian.sources \
      && apt-get update \
      && echo "ttf-mscorefonts-installer msttcorefonts/accepted-mscorefonts-eula select true" | debconf-set-selections \
      && apt-get install -y --no-install-recommends ttf-mscorefonts-installer \
      && ls /usr/share/fonts/truetype/msttcorefonts/Arial_Bold.ttf; \
    fi \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/crdl /usr/local/bin/crdl
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

ENV CRDL_CONFIG=/config/config.toml \
    CRDL_HOST=0.0.0.0 \
    CRDL_PORT=8787 \
    HOME=/config
VOLUME ["/config", "/downloads"]
WORKDIR /downloads
EXPOSE 8787

ENTRYPOINT ["/usr/bin/tini", "--", "docker-entrypoint.sh"]
CMD ["web"]
