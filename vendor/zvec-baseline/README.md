# Vendored baseline zvec C API (x86_64)

This directory contains the x86_64 baseline build of `libzvec_c_api.so` used by
the fnOS FPK and the Docker image. It replaces the upstream prebuilt for amd64
so RayRAG starts on CPUs without AVX2 (for example Intel Celeron
N5105/N5095/N6005, Tremont).

- Upstream source: <https://github.com/alibaba/zvec>, commit
  `30d662db4d2467937d843443074b34743bcc9baa` (2026-11-06).
- License: Apache-2.0, see `LICENSE` in this directory.
- File: `x86_64/libzvec_c_api.so`
- SHA256: `faffd5c1ae0a6bf5fed95d7a70053dc545584c20e33bf1516114df3d0f33d719`
- Exports the same 380 `zvec_*` C API symbols as the upstream zvec-rust 0.9.0
  prebuilt, and is linked against the same glibc/libstdc++ baseline.

## Why it is vendored

The published upstream prebuilt is compiled with a high x86 microarchitecture
baseline. On machines without AVX2, loading it can raise `SIGILL` before
RayRAG can write a log line (GitHub issue #3). This build disables automatic
host-CPU detection and compiles base code for `x86-64-v2` while keeping the
runtime-dispatched AVX2/AVX-512 kernels for capable CPUs.

## How it was built

```bash
# zvec source checkout at 30d662db4d2467937d843443074b34743bcc9baa
git submodule update --init --depth 1
cmake -S . -B build-baseline-x86 -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX=/tmp/zvec-baseline-install \
  -DBUILD_TOOLS=OFF -DBUILD_PYTHON_BINDINGS=OFF -DBUILD_C_BINDINGS=ON \
  -DBUILD_ZVEC_SHARED=ON -DBUILD_ZVEC_CORE_SHARED=ON -DBUILD_ZVEC_AILEGO_SHARED=ON \
  -DENABLE_WERROR=OFF -DAUTO_DETECT_ARCH=OFF \
  -DCMAKE_C_FLAGS=-march=x86-64-v2 -DCMAKE_CXX_FLAGS=-march=x86-64-v2
cmake --build build-baseline-x86 --target install --parallel 12
cp /tmp/zvec-baseline-install/lib/libzvec_c_api.so x86_64/libzvec_c_api.so
```

The startup scripts select this baseline library by default; the `rayrag-json`
no-zvec binary remains available as an explicit fallback (`RAYRAG_FPK_FORCE_JSON=1`
or `RAYRAG_FORCE_JSON=1`).
