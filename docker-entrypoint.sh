#!/bin/sh
set -eu

# The image's static assets (`/opt/rayrag-static`) are the source of truth: the
# state volume keeps them under `/app/web/static` so the app can serve them next
# to its state files, but a volume outlives an upgrade. Seed it on first boot and
# refresh it on every boot, so a new release's assets (pdf.js, icons, the shell)
# actually reach the running container instead of the ones the first boot copied.
mkdir -p /app/web/static
cp -a /opt/rayrag-static/. /app/web/static/

# The published zvec prebuilt needs AVX2 on x86_64.  On CPUs without AVX2
# (Tremont/N5105 and similar) loading it raises SIGILL before any log line can
# be written, so fall back to the bundled JSON-index binary instead.
binary=rayrag
if [ "$(uname -m)" = "x86_64" ]; then
  if [ "${RAYRAG_FORCE_JSON:-0}" = "1" ] || ! grep -qw avx2 /proc/cpuinfo 2>/dev/null; then
    if [ -x /usr/local/bin/rayrag-json ]; then
      echo "rayrag-entrypoint: CPU lacks AVX2 (or RAYRAG_FORCE_JSON=1); using the JSON-index fallback (rayrag-json)" >&2
      binary=rayrag-json
      export RAYRAG_VECTOR_BACKEND=json
    else
      echo "rayrag-entrypoint: CPU lacks AVX2 and /usr/local/bin/rayrag-json is missing" >&2
      exit 1
    fi
  fi
fi
exec "$binary" "$@"