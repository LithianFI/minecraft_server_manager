# syntax=docker/dockerfile:1

# ── Build ──────────────────────────────────────────────────────────────────────
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release && cp target/release/minecraft_server_manager /msm

# ── Java runtimes ──────────────────────────────────────────────────────────────
# Modpacks need different Java versions: 8 (≤1.16), 17 (1.17–1.20.4), 21 (1.20.5–1.21.x), 25 (26.x)
FROM eclipse-temurin:8-jre  AS java8
FROM eclipse-temurin:17-jre AS java17
FROM eclipse-temurin:21-jre AS java21
FROM eclipse-temurin:25-jre AS java25

# ── Proton Drive CLI ───────────────────────────────────────────────────────────
# Fixed version: its options have changed between releases. Checksums are from
# https://proton.me/download/drive/cli/version.json
FROM debian:bookworm-slim AS proton
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl
RUN set -e; case "$(dpkg --print-architecture)" in \
      amd64) build=linux-x64;   sum=3533025ba69ae112b64e3e01fbcc1ad0688136a4043f6cf6a72886967d85fdcd9ec235479c2e113171614be5225bfba93427509a05ca5aa6071d924fa7e91ca8 ;; \
      arm64) build=linux-arm64; sum=c8d5a6b174e57f06d05cb5483400b9963faf58e743b6b33706bb73ecff718047ffce6b439994255b94b5b226b90d2e91bef7418ec96c1c3f5d8bf39b6cd01321 ;; \
      *) echo "Proton has no Drive CLI for this processor" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /proton-drive "https://proton.me/download/drive/cli/0.9.0/$build/proton-drive"; \
    echo "$sum  /proton-drive" | sha512sum -c -; \
    chmod 755 /proton-drive

# ── Runtime ────────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates gnupg pass tini tzdata \
    && rm -rf /var/lib/apt/lists/*

# MSM discovers Java installs in /usr/lib/jvm by directory name (temurin-<version>)
COPY --from=java8  /opt/java/openjdk /usr/lib/jvm/temurin-8
COPY --from=java17 /opt/java/openjdk /usr/lib/jvm/temurin-17
COPY --from=java21 /opt/java/openjdk /usr/lib/jvm/temurin-21
COPY --from=java25 /opt/java/openjdk /usr/lib/jvm/temurin-25

COPY --from=build /msm /usr/local/bin/msm
# For cloud backups, with gnupg and pass to store the login
COPY --from=proton /proton-drive /usr/local/bin/proton-drive

RUN useradd --uid 1000 --create-home --home-dir /home/msm msm \
    && mkdir -p /data/msm \
    && chown -R msm:msm /data

# All MSM state (config, instances, servers, backups) lives in /data/msm
ENV XDG_DATA_HOME=/data \
    PATH=/usr/lib/jvm/temurin-21/bin:$PATH

USER msm
VOLUME /data
EXPOSE 8080 25565

# tini forwards SIGTERM to MSM, which stops running servers cleanly before exiting
ENTRYPOINT ["tini", "--", "msm"]
