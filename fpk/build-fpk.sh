#!/usr/bin/env bash
# Build the RayRAG fnOS package (.fpk).
#
# Usage: fpk/build-fpk.sh [--skip-build]
#
# Environment:
#   RAYRAG_FPK_OUT          output directory (default: dist)
#   RAYRAG_FPK_STAGE        staging directory (default: build/fpk-stage)
#   RAYRAG_FPK_CACHE        cache directory (default: build/fpk-cache)
#   RAYRAG_FPK_ARCH         target architecture: x86_64 (default on x86 hosts) or
#                           aarch64 (default on ARM hosts)
#   RAYRAG_FPK_BINARY       prebuilt rayrag binary (default: target/release/rayrag,
#                           or target/aarch64-unknown-linux-gnu/release/rayrag for arm)
#   RAYRAG_ZVEC_LIB         libzvec_c_api.so path
#                           (default: vendor/zvec-baseline/x86_64/libzvec_c_api.so
#                           for x86_64 when present, else
#                           $HOME/.local/lib/zvec/0.9.0/libzvec_c_api.so;
#                           or .../0.9.0-aarch64/libzvec_c_api.so for arm)
#   RAYRAG_FPK_BUILD_JSON   build the no-zvec JSON-index fallback for x86_64
#                           (default: 1; set 0 to skip)
#   RAYRAG_FPK_JSON_BINARY  prebuilt JSON-index binary
#                           (default: target/release/rayrag-json)
#   RAYRAG_FPK_FEATURES     cargo feature list (default: postgres-backend,zvec-backend)
#   RAYRAG_FPK_DOCLING_ML   set to 1 to add the opt-in docling-ml feature;
#                           the build then needs a prebuilt ONNX
#                           Runtime downloaded from cdn.pyke.io unless
#                           ORT_CACHE_DIR / ORT_LIB_LOCATION is pre-seeded.
#   RAYRAG_FPK_DOCLING_MODELS
#                           optional pre-fetched models directory to bundle as
#                           app/runtime/.models (requires docling-ml). Fetch it
#                           with scripts/fetch-docling-models.sh; this script
#                           never downloads models and the default FPK bundles none.
#   RAYRAG_FPK_PG_ARCHIVE   pre-downloaded portable PostgreSQL archive (.txz)
#   RAYRAG_FPK_PG_URL       portable PostgreSQL archive URL
#   RAYRAG_FPK_PG_VERSION   portable PostgreSQL version (default: 18.7.0)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
OUT_DIR="${RAYRAG_FPK_OUT:-$ROOT/dist}"
STAGE_DIR="${RAYRAG_FPK_STAGE:-$ROOT/build/fpk-stage}"
CACHE_DIR="${RAYRAG_FPK_CACHE:-$ROOT/build/fpk-cache}"

# Architecture decides the binary directory, bundled native libraries, PostgreSQL
# flavour and the manifest's platform field. Native builds run the bundled
# PostgreSQL and the rayrag binary as a sanity check; cross builds inspect the ELF
# architecture instead, because those binaries cannot execute on this host.
ARCH_RAW="${RAYRAG_FPK_ARCH:-$(uname -m)}"
case "$ARCH_RAW" in
    x86_64|amd64)
        FPK_ARCH=x86_64
        FPK_TRIPLE=x86_64-unknown-linux-gnu
        FPK_PLATFORM=x86
        PG_FLAVOR=linux-amd64
        PG_TXZ=postgres-linux-x86_64.txz
        FPK_STRIP=strip
        BINARY="${RAYRAG_FPK_BINARY:-$ROOT/target/release/rayrag}"
        # Prefer the vendored x86-64-v2 baseline library so the FPK runs on
        # no-AVX2 NAS CPUs (N5105/Tremont) while retaining runtime-dispatched
        # AVX2/AVX-512 kernels on capable hosts.
        VENDOR_BASELINE="$ROOT/vendor/zvec-baseline/x86_64/libzvec_c_api.so"
        if [ -f "$VENDOR_BASELINE" ]; then
            ZVEC_DEFAULT="$VENDOR_BASELINE"
        else
            ZVEC_DEFAULT="$HOME/.local/lib/zvec/0.9.0/libzvec_c_api.so"
        fi
        PG_DIR="$CACHE_DIR/pgsql"
        ;;
    aarch64|arm64|arm)
        FPK_ARCH=aarch64
        FPK_TRIPLE=aarch64-unknown-linux-gnu
        FPK_PLATFORM=arm
        PG_FLAVOR=linux-arm64v8
        PG_TXZ=postgres-linux-arm_64.txz
        FPK_STRIP=aarch64-linux-gnu-strip
        BINARY="${RAYRAG_FPK_BINARY:-$ROOT/target/$FPK_TRIPLE/release/rayrag}"
        VENDOR_BASELINE=""
        ZVEC_DEFAULT="$HOME/.local/lib/zvec/0.9.0-aarch64/libzvec_c_api.so"
        PG_DIR="$CACHE_DIR/pgsql-$FPK_ARCH"
        ;;
    *)
        echo "build-fpk: unsupported RAYRAG_FPK_ARCH '$ARCH_RAW' (use x86_64 or aarch64)" >&2
        exit 1
        ;;
esac
ZVEC_LIB="${RAYRAG_ZVEC_LIB:-$ZVEC_DEFAULT}"
# The FPK startup script checks this marker before choosing the JSON fallback
# on CPUs without AVX2: a baseline zvec library runs there directly.
BASELINE_ZVEC=0
if [ "$FPK_ARCH" = "x86_64" ] && [ -f "$VENDOR_BASELINE" ] && [ -f "$ZVEC_LIB" ]; then
    if [ "$(sha256sum "$ZVEC_LIB" | awk '{print $1}')" = "$(sha256sum "$VENDOR_BASELINE" | awk '{print $1}')" ]; then
        BASELINE_ZVEC=1
    fi
fi
JSON_BINARY="${RAYRAG_FPK_JSON_BINARY:-$ROOT/target/release/rayrag-json}"
BUILD_JSON="${RAYRAG_FPK_BUILD_JSON:-1}"
FEATURES="${RAYRAG_FPK_FEATURES:-postgres-backend,zvec-backend}"
if [ "${RAYRAG_FPK_DOCLING_ML:-0}" = "1" ] && ! echo ",$FEATURES," | grep -q ',docling-ml,'; then
  FEATURES="$FEATURES,docling-ml"
fi
DOCLING_ML_ENABLED=0
if echo ",$FEATURES," | grep -q ',docling-ml,'; then
  DOCLING_ML_ENABLED=1
fi
DOCLING_MODELS_SRC="${RAYRAG_FPK_DOCLING_MODELS:-}"
if [ -n "$DOCLING_MODELS_SRC" ]; then
  case "$DOCLING_MODELS_SRC" in /*) ;; *) DOCLING_MODELS_SRC="$ROOT/$DOCLING_MODELS_SRC" ;; esac
  if [ "$DOCLING_ML_ENABLED" != 1 ]; then
    echo "build-fpk: RAYRAG_FPK_DOCLING_MODELS requires docling-ml; set RAYRAG_FPK_DOCLING_ML=1 or add docling-ml to RAYRAG_FPK_FEATURES" >&2
    exit 1
  fi
  if [ ! -d "$DOCLING_MODELS_SRC" ]; then
    echo "build-fpk: RAYRAG_FPK_DOCLING_MODELS is not a directory: $DOCLING_MODELS_SRC" >&2
    exit 1
  fi
  if [ ! -f "$DOCLING_MODELS_SRC/layout_heron_int8.onnx" ] && [ ! -f "$DOCLING_MODELS_SRC/layout_heron.onnx" ]; then
    echo "build-fpk: no layout model under $DOCLING_MODELS_SRC (expected layout_heron_int8.onnx or layout_heron.onnx); fetch with scripts/fetch-docling-models.sh --models-dir $DOCLING_MODELS_SRC" >&2
    exit 1
  fi
fi
PG_VERSION="${RAYRAG_FPK_PG_VERSION:-18.7.0}"
PG_URL="${RAYRAG_FPK_PG_URL:-https://maven.aliyun.com/repository/public/io/zonky/test/postgres/embedded-postgres-binaries-$PG_FLAVOR/$PG_VERSION/embedded-postgres-binaries-$PG_FLAVOR-$PG_VERSION.jar}"
PG_ARCHIVE="${RAYRAG_FPK_PG_ARCHIVE:-$CACHE_DIR/$PG_TXZ}"

SKIP_BUILD="${1:-}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "build-fpk: could not read the version from Cargo.toml" >&2
  exit 1
fi
MANIFEST_VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*//p' fpk/manifest | head -n 1 | tr -d '[:space:]')"
if [ "$MANIFEST_VERSION" != "$VERSION" ]; then
  echo "build-fpk: fpk/manifest version '$MANIFEST_VERSION' does not match Cargo.toml '$VERSION'; update both before packaging" >&2
  exit 1
fi

if ! command -v fnpack >/dev/null 2>&1; then
  echo "build-fpk: fnpack is required (https://developer.fnnas.com/docs/cli/fnpack/)" >&2
  exit 1
fi
FNPACK_VERSION="$(fnpack --help 2>&1 | sed -n 's/^Version \([0-9][0-9.]*\).*/\1/p' | head -n 1)"
if [ -z "$FNPACK_VERSION" ] || [ "$(printf '1.3.3\n%s\n' "$FNPACK_VERSION" | sort -V | head -n 1)" != "1.3.3" ]; then
  echo "build-fpk: fnpack 1.3.3+ is required (found: $FNPACK_VERSION)" >&2
  echo "download: https://developer.fnnas.com/docs/cli/fnpack/" >&2
  exit 1
fi
# fnpack 1.3.3 makes package signing explicit. Use --nosign by default for
# local sideload/GitHub releases; set RAYRAG_FNPACK_KEY and RAYRAG_FNPACK_CERT
# to sign with a developer certificate instead.
FNPACK_BUILD_ARGS=(--nosign)
if [ -n "${RAYRAG_FNPACK_KEY:-}" ] || [ -n "${RAYRAG_FNPACK_CERT:-}" ]; then
  if [ -z "${RAYRAG_FNPACK_KEY:-}" ] || [ -z "${RAYRAG_FNPACK_CERT:-}" ]; then
    echo "build-fpk: set both RAYRAG_FNPACK_KEY and RAYRAG_FNPACK_CERT, or neither" >&2
    exit 1
  fi
  # fnpack runs inside the staging directory, so hand it absolute paths; otherwise
  # the relative paths documented in fpk/README.md only work from the repo root.
  case "$RAYRAG_FNPACK_KEY" in /*) ;; *) RAYRAG_FNPACK_KEY="$ROOT/$RAYRAG_FNPACK_KEY" ;; esac
  case "$RAYRAG_FNPACK_CERT" in /*) ;; *) RAYRAG_FNPACK_CERT="$ROOT/$RAYRAG_FNPACK_CERT" ;; esac
  FNPACK_BUILD_ARGS=(--key "$RAYRAG_FNPACK_KEY" --cert "$RAYRAG_FNPACK_CERT")
fi

echo "== RayRAG fnOS package $VERSION"

if [ "$SKIP_BUILD" != "--skip-build" ]; then
  if [ "$DOCLING_ML_ENABLED" = 1 ]; then
    echo "== docling-ml enabled ($FEATURES): ONNX Runtime must be pre-cached (ORT_CACHE_DIR/ORT_LIB_LOCATION) or downloadable from cdn.pyke.io"
  fi
  echo "== cargo build --release"
  cargo build --release --locked --features "$FEATURES"
  if [ "$FPK_ARCH" = "x86_64" ] && [ "$BUILD_JSON" != "0" ]; then
    # Keep the zvec binary out of cargo's output path while the no-zvec build
    # runs, then package both.  This lets the FPK start on Tremont/N5105 CPUs
    # that cannot load the published zvec prebuilt at all.
    ZVEC_BINARY="${BINARY}.zvec"
    cp -f "$BINARY" "$ZVEC_BINARY"
    JSON_FEATURES="postgres-backend"
    if [ "$DOCLING_ML_ENABLED" = 1 ]; then
      JSON_FEATURES="${JSON_FEATURES},docling-ml"
    fi
    echo "== cargo build --release (JSON fallback, no zvec)"
    cargo build --release --locked --no-default-features --features "$JSON_FEATURES"
    cp -f "$ROOT/target/release/rayrag" "$JSON_BINARY"
    BINARY="$ZVEC_BINARY"
  fi
fi
if [ ! -x "$BINARY" ]; then
  echo "build-fpk: rayrag binary not found at $BINARY" >&2
  exit 1
fi
if [ ! -f "$ZVEC_LIB" ]; then
  echo "build-fpk: libzvec_c_api.so not found at $ZVEC_LIB" >&2
  exit 1
fi

mkdir -p "$CACHE_DIR"
if [ ! -d "$PG_DIR/bin" ]; then
  if [ ! -f "$PG_ARCHIVE" ]; then
    echo "== downloading portable PostgreSQL $PG_VERSION (China mirror)"
    tmpjar="$CACHE_DIR/embedded-postgres-binaries.jar"
    curl -fL --retry 3 -m 600 -o "$tmpjar" "$PG_URL"
    unzip -o -q "$tmpjar" "$PG_TXZ" -d "$CACHE_DIR"
    rm -f "$tmpjar"
    if [ ! -f "$CACHE_DIR/$PG_TXZ" ]; then
      echo "build-fpk: archive did not contain $PG_TXZ" >&2
      exit 1
    fi
  fi
  mkdir -p "$PG_DIR"
  tar -xJf "$PG_ARCHIVE" -C "$PG_DIR"
fi
if [ ! -x "$PG_DIR/bin/initdb" ]; then
  echo "build-fpk: portable PostgreSQL is incomplete under $PG_DIR" >&2
  exit 1
fi

echo "== staging package"
rm -rf "$STAGE_DIR/rayrag"
mkdir -p "$STAGE_DIR/rayrag/app/runtime/lib"
STAGE="$STAGE_DIR/rayrag"
cp -a fpk/manifest fpk/LICENSE NOTICE fpk/ICON.PNG fpk/ICON_256.PNG "$STAGE/"
cp -a fpk/config fpk/cmd fpk/wizard "$STAGE/"
mkdir -p "$STAGE/app/ui"
cp -a fpk/app/ui/config fpk/app/ui/images "$STAGE/app/ui/"
sed -i "s/^version               = .*/version               = $VERSION/" "$STAGE/manifest"
sed -i "s/^platform              = .*/platform              = $FPK_PLATFORM/" "$STAGE/manifest"
cp -a "$BINARY" "$STAGE/app/runtime/rayrag"
"$FPK_STRIP" --strip-unneeded "$STAGE/app/runtime/rayrag" 2>/dev/null || true
chmod 755 "$STAGE/app/runtime/rayrag"
if [ "$FPK_ARCH" = "x86_64" ] && [ "$BUILD_JSON" != "0" ]; then
  if [ ! -x "$JSON_BINARY" ]; then
    echo "build-fpk: JSON fallback binary not found at $JSON_BINARY (build with --no-default-features --features postgres-backend, or set RAYRAG_FPK_BUILD_JSON=0 to skip)" >&2
    exit 1
  fi
  cp -a "$JSON_BINARY" "$STAGE/app/runtime/rayrag-json"
  "$FPK_STRIP" --strip-unneeded "$STAGE/app/runtime/rayrag-json" 2>/dev/null || true
  chmod 755 "$STAGE/app/runtime/rayrag-json"
fi
cp -a web/static "$STAGE/app/runtime/static"
cp -a "$ZVEC_LIB" "$STAGE/app/runtime/lib/libzvec_c_api.so"
if [ "$BASELINE_ZVEC" = "1" ]; then
    : > "$STAGE/app/runtime/lib/.baseline-zvec"
fi
if [ -n "$DOCLING_MODELS_SRC" ]; then
  echo "== bundling Docling models from $DOCLING_MODELS_SRC"
  mkdir -p "$STAGE/app/runtime/.models"
  cp -a "$DOCLING_MODELS_SRC/." "$STAGE/app/runtime/.models/"
  MODEL_MB="$(du -sm "$STAGE/app/runtime/.models" | awk '{print $1}')"
  echo "   bundled models: ${MODEL_MB} MB at app/runtime/.models (found beside the rayrag executable)"
  echo "   verify with: scripts/fetch-docling-models.sh --verify-only --models-dir $DOCLING_MODELS_SRC"
elif [ "$DOCLING_ML_ENABLED" = 1 ]; then
  echo "== note: docling-ml enabled without bundled models; set DOCLING_RS_MODELS_DIR or place .models/ beside app/runtime/rayrag" >&2
  echo "   fetch with: scripts/fetch-docling-models.sh --models-dir /path/to/.models" >&2
fi
if [ "$DOCLING_ML_ENABLED" = 1 ]; then
  mkdir -p "$STAGE/app/runtime/tools"
  cp -a "$ROOT/scripts/fetch-docling-models.sh" "$ROOT/scripts/docling-models.tsv" "$STAGE/app/runtime/tools/"
  chmod 755 "$STAGE/app/runtime/tools/fetch-docling-models.sh"
  chmod 644 "$STAGE/app/runtime/tools/docling-models.tsv"
fi
cp -a "$PG_DIR" "$STAGE/app/runtime/pgsql"
find "$STAGE/cmd" -type f -exec chmod 755 {} +
chmod 644 "$STAGE/manifest" "$STAGE/NOTICE" "$STAGE/config/privilege" "$STAGE/config/resource" "$STAGE/wizard/install" "$STAGE/wizard/config" "$STAGE/app/ui/config" "$STAGE/LICENSE"
chmod 644 "$STAGE"/ICON*.PNG "$STAGE"/app/ui/images/*.png

echo "== sanity check: bundled PostgreSQL and RayRAG"
if [ "$FPK_ARCH" = "$(uname -m)" ]; then
  PGTEST="$(mktemp -d)"
  trap 'rm -rf "$PGTEST"' EXIT
  (umask 077; printf 'admin\n' >"$PGTEST/pw")
  LD_LIBRARY_PATH="$STAGE/app/runtime/pgsql/lib" "$STAGE/app/runtime/pgsql/bin/initdb" \
    -D "$PGTEST/data" -U admin --pwfile="$PGTEST/pw" --encoding=UTF8 --locale=C >"$PGTEST/initdb.log" 2>&1
  LD_LIBRARY_PATH="$STAGE/app/runtime/lib:$STAGE/app/runtime/pgsql/lib" "$STAGE/app/runtime/rayrag" --version
  if [ -x "$STAGE/app/runtime/rayrag-json" ]; then
    "$STAGE/app/runtime/rayrag-json" --version
  fi
  rm -rf "$PGTEST"
else
  # Cross build: the bundled binaries cannot run here, so verify their ELF class
  # instead of pretending the native smoke test ran.
  file "$STAGE/app/runtime/rayrag" | grep -q "ARM aarch64" || {
    echo "build-fpk: rayrag binary is not aarch64" >&2
    file "$STAGE/app/runtime/rayrag" >&2
    exit 1
  }
  file "$STAGE/app/runtime/pgsql/bin/postgres" | grep -q "ARM aarch64" || {
    echo "build-fpk: bundled PostgreSQL is not aarch64" >&2
    file "$STAGE/app/runtime/pgsql/bin/postgres" >&2
    exit 1
  }
  echo "== cross-arch package: skipped native initdb run"
fi

echo "== fnpack build"
(cd "$STAGE" && fnpack build "${FNPACK_BUILD_ARGS[@]}")
mkdir -p "$OUT_DIR"
OUT="$OUT_DIR/rayrag_${VERSION}_${FPK_ARCH}.fpk"
mv "$STAGE/rayrag.fpk" "$OUT"
echo "== built $OUT"
ls -lh "$OUT"
sha256sum "$OUT"
