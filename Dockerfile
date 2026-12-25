# RayRAG image — works from mainland-China and global networks alike.
#
# Network selection:
#   RAYRAG_MIRROR_PROFILE=auto   probe a domestic mirror, fall back to upstream
#   RAYRAG_MIRROR_PROFILE=cn     Tsinghua apt mirror + rsproxy crates.io +
#                                ghfast.top GitHub proxy
#   RAYRAG_MIRROR_PROFILE=global deb.debian.org + crates.io + github.com
# Every individual URL stays overridable (DEBIAN_MIRROR, ZVEC_RELEASE_BASE, ...).
#
# The zvec Rust crates are vendored under vendor/zvec-rust (see VENDOR.md), so
# the image build links the prebuilt native library from a release mirror and
# never clones the upstream repository/submodules.

ARG RUST_IMAGE=rust:1.101.0-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim
FROM ${RUST_IMAGE} AS builder

ARG RAYRAG_MIRROR_PROFILE=auto
ARG DEBIAN_MIRROR=
ARG DEBIAN_SECURITY_MIRROR=
COPY docker/mirror-setup.sh /usr/local/bin/rayrag-mirror-setup
RUN chmod 0755 /usr/local/bin/rayrag-mirror-setup \
 && rayrag-mirror-setup "${RAYRAG_MIRROR_PROFILE}" "${DEBIAN_MIRROR}" "${DEBIAN_SECURITY_MIRROR}" builder curl git

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY vendor ./vendor

# zvec is RayRAG's vector backend, so the image builds with it by default;
# pass --build-arg RAYRAG_FEATURES=postgres-backend for a JSON-index-only image.
# The optional `docling-ml` feature adds the full Docling ONNX pipeline
# (layout / TableFormer / OCR); it is NOT part of the default image because
# the build downloads a prebuilt ONNX Runtime and the runtime needs the
# Docling model files mounted under `/app/.models` (or DOCLING_RS_MODELS_DIR).
# Opt in with --build-arg RAYRAG_DOCLING_ML=1 or add docling-ml to
# --build-arg RAYRAG_FEATURES. Building it fetches a prebuilt ONNX Runtime
# from cdn.pyke.io (ort-sys `download-binaries`) unless the ORT cache mount
# is pre-seeded; offline image builds must pre-seed /opt/ort-cache (host
# builds can also point ORT_LIB_LOCATION at a local runtime). Models
# (~311 MB int8 / ~468 MB fp32) are never
# baked into the image: mount them at /app/.models or set
# DOCLING_RS_MODELS_DIR, then audit with
# /opt/rayrag/fetch-docling-models.sh --verify-only --models-dir /app/.models
ARG RAYRAG_FEATURES=postgres-backend,zvec-backend
ARG RAYRAG_DOCLING_ML=0
ARG ZVEC_RUST_VERSION=0.9.0
ARG ZVEC_RELEASE_BASE=https://xget.xi-xu.me/gh/zvec-ai/zvec-rust/releases/download
ARG ZVEC_RELEASE_FALLBACK_BASE=https://github.com/zvec-ai/zvec-rust/releases/download
# Bounded zvec download: a stalled mirror used to hang the build forever
# because the fetch had no connect/overall timeout. Both attempts are capped and
# fall back to the other mirror; raise it for very slow links.
ARG ZVEC_DOWNLOAD_TIMEOUT=900
ARG TARGETARCH
# Supplied by docker compose from `git rev-parse --short HEAD`; the build
# context has no .git, so build.rs cannot discover it on its own.
ARG RAYRAG_BUILD_GIT_REV=
# Prebuilt ONNX Runtime archives downloaded by ort-sys (docling-ml builds).
# Kept in a cache mount shared across rebuilds; pre-seed it for offline builds.
ENV ORT_CACHE_DIR=/opt/ort-cache
# BuildKit cache mounts: the crates.io registry, the git checkouts (a git dependency
# pulls its whole history — the arrow repository alone is ~250k objects) and the target
# directory are reused between builds, so a rebuild only recompiles what changed. The
# binary is copied out of the cached target dir into the image because a cache mount is
# not part of the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    --mount=type=cache,target=/opt/ort-cache,sharing=locked \
    set -eux; \
    FEATURES="${RAYRAG_FEATURES}"; \
    if [ "${RAYRAG_DOCLING_ML}" = "1" ] && ! echo ",${FEATURES}," | grep -q ',docling-ml,'; then \
      FEATURES="${FEATURES},docling-ml"; \
    fi; \
    if echo ",${FEATURES}," | grep -q ',docling-ml,'; then \
      echo "== docling-ml enabled: ONNX Runtime fetched from cdn.pyke.io unless /opt/ort-cache is pre-seeded; runtime models must be mounted (not baked in)"; \
    fi; \
    # Point the git dependency at the vendored crates so the build performs no
    # GitHub fetch; the lock file keeps every other dependency pinned.
    printf '\n[patch."https://github.com/zvec-ai/zvec-rust"]\nzvec-rust = { path = "/src/vendor/zvec-rust/zvec" }\nzvec-rust-sys = { path = "/src/vendor/zvec-rust/zvec-sys" }\n' >> Cargo.toml; \
    mkdir -p /opt/zvec/lib; \
    if echo ",${FEATURES}," | grep -q ',zvec-backend,'; then \
      if [ "${TARGETARCH:-amd64}" = "amd64" ] && [ -f /src/vendor/zvec-baseline/x86_64/libzvec_c_api.so ]; then \
        echo "== using vendored baseline zvec (x86-64-v2) for amd64"; \
        cp /src/vendor/zvec-baseline/x86_64/libzvec_c_api.so /opt/zvec/lib/libzvec_c_api.so; \
        : > /opt/zvec/lib/.baseline-zvec; \
      else \
        profile="$(cat /etc/rayrag-mirror-profile)"; \
        case "${TARGETARCH:-amd64}" in \
          amd64) rust_target=x86_64-unknown-linux-gnu ;; \
          arm64) rust_target=aarch64-unknown-linux-gnu ;; \
          *) echo "Unsupported zvec Docker architecture: ${TARGETARCH}" >&2; exit 1 ;; \
        esac; \
        asset="v${ZVEC_RUST_VERSION}/zvec-prebuilt-${rust_target}.tar.gz"; \
        if [ "${profile}" = "cn" ]; then \
          primary_url="${ZVEC_RELEASE_BASE}/${asset}"; \
          fallback_url="${ZVEC_RELEASE_FALLBACK_BASE}/${asset}"; \
        else \
          primary_url="${ZVEC_RELEASE_FALLBACK_BASE}/${asset}"; \
          fallback_url="${ZVEC_RELEASE_BASE}/${asset}"; \
        fi; \
        if ! curl -fsSL --connect-timeout 20 --max-time "${ZVEC_DOWNLOAD_TIMEOUT}" \
             --retry 3 --retry-delay 2 --retry-all-errors \
             "$primary_url" -o /tmp/zvec.tar.gz; then \
          echo "Primary zvec mirror failed within ${ZVEC_DOWNLOAD_TIMEOUT}s; trying the configured fallback" >&2; \
          rm -f /tmp/zvec.tar.gz; \
          curl -fsSL --connect-timeout 20 --max-time "${ZVEC_DOWNLOAD_TIMEOUT}" \
            --retry 3 --retry-delay 2 --retry-all-errors \
            "$fallback_url" -o /tmp/zvec.tar.gz; \
        fi; \
        tar xzf /tmp/zvec.tar.gz -C /opt/zvec/lib; \
        rm /tmp/zvec.tar.gz; \
      fi; \
      test -f /opt/zvec/lib/libzvec_c_api.so; \
    fi; \
    ZVEC_LIB_DIR=/opt/zvec/lib LIBRARY_PATH=/opt/zvec/lib ZVEC_STRICT_LIB=1 \
      cargo build --release --features "${FEATURES}"; \
    install -D -m 0755 target/release/rayrag /usr/local/bin/rayrag-built; \
    if echo ",${FEATURES}," | grep -q ',zvec-backend,'; then \
      echo "== building JSON-index fallback binary (no zvec)"; \
      JSON_FEATURES="postgres-backend"; \
      if echo ",${FEATURES}," | grep -q ',docling-ml,'; then JSON_FEATURES="${JSON_FEATURES},docling-ml"; fi; \
      cargo build --release --no-default-features --features "${JSON_FEATURES}"; \
    fi; \
    install -D -m 0755 target/release/rayrag /usr/local/bin/rayrag-json-built

FROM ${RUNTIME_IMAGE}

ARG RAYRAG_MIRROR_PROFILE=auto
ARG DEBIAN_MIRROR=
ARG DEBIAN_SECURITY_MIRROR=
COPY docker/mirror-setup.sh /usr/local/bin/rayrag-mirror-setup
RUN chmod 0755 /usr/local/bin/rayrag-mirror-setup \
 && rayrag-mirror-setup "${RAYRAG_MIRROR_PROFILE}" "${DEBIAN_MIRROR}" "${DEBIAN_SECURITY_MIRROR}" base curl libssl3 zlib1g python3 nodejs openssh-client sshpass chromium fonts-noto-cjk ffmpeg ghostscript
# `openssh-client` backs the SSH sandbox provider (`src/ssh_exec.rs`, upstream
# `agent/sandbox/providers/ssh.py`); `sshpass` only carries password auth.
# `chromium` + CJK fonts back the `type=web` upload (URL → PDF); the image grows
# by roughly the browser package, which is the cost of matching upstream.
# `ghostscript` (`gs`) backs local PDF page rendering for scanned-page OCR and
# remote-parser figure crops (`src/parser/pdf_render.rs`); parsing still falls
# back with a warning when gs is absent on host/FPK installs.
ENV RAYRAG_CHROMIUM_BIN=/usr/bin/chromium

WORKDIR /app
COPY --from=builder /usr/local/bin/rayrag-built /usr/local/bin/rayrag
COPY --from=builder /usr/local/bin/rayrag-json-built /usr/local/bin/rayrag-json
COPY --from=builder /opt/zvec/lib /opt/zvec/lib
COPY vendor/zvec-baseline/LICENSE /opt/zvec/LICENSE.zvec
COPY web/static /opt/rayrag-static
COPY docker-entrypoint.sh /usr/local/bin/rayrag-entrypoint
# Offline model tooling for docling-ml images (models themselves stay outside
# the image, under a mounted /app/.models or DOCLING_RS_MODELS_DIR).
COPY scripts/fetch-docling-models.sh scripts/docling-models.tsv /opt/rayrag/
RUN chmod 0755 /usr/local/bin/rayrag-entrypoint /opt/rayrag/fetch-docling-models.sh \
    && mkdir -p /app/web

ENV RUST_LOG=info \
    LD_LIBRARY_PATH=/opt/zvec/lib
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=5s --start-period=20s --retries=5 \
  CMD curl -fsS http://127.0.0.1:8080/api/v1/system/healthz >/dev/null || exit 1
ENTRYPOINT ["rayrag-entrypoint"]
CMD ["serve", "--port", "8080"]
