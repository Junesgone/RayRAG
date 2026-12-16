# RayRAG for fnOS (FPK package)

RayRAG ships as a native fnOS application: install the `.fpk` from the fnOS App Center,
open the desktop icon, and the Rust server starts with its own bundled PostgreSQL 18 and
zvec vector store. No Docker, no external database, no MySQL.

- Package ID: `rayrag`
- Default port: **9395** (open `http://<NAS-IP>:9395`). If 9395 is already in use, RayRAG automatically starts on the next free port (9396, 9397, ...), updates the desktop entry link to that port, and records it in `/vol1/@appdata/rayrag/rayrag.env` (`RAYRAG_PORT`) and `/vol1/@appdata/rayrag/rayrag-fpk.log`.
- First login: **register any account**; the first registration becomes the administrator (the first-run guide then writes the configuration).
- Data directory (visible in File Manager): `rayrag/` share on the volume you pick

---

## Install on fnOS

1. Download `rayrag_<version>_x86_64.fpk` (x86 devices) or `rayrag_<version>_aarch64.fpk`
   (ARM devices) from the GitHub Releases of this repository.
2. Open the fnOS **App Center**, click **Manual install** (设置 → 应用中心 → 手动安装),
   choose the `.fpk` file and confirm.
3. The install wizard asks for the bundled PostgreSQL password. Keep `admin`
   (the default) or choose your own (letters, digits and `. _ -`). The same value is
   written to the RayRAG environment file.
4. Wait for the install to finish; the app card shows **Start**. RayRAG starts
   automatically after install.
5. Click the RayRAG card (it opens the port actually chosen, normally 9395; see `/vol1/@appdata/rayrag/rayrag.env` for `RAYRAG_PORT`) and register your account.
   The first registration becomes the administrator, and its password is synchronized
   to the bundled PostgreSQL role.

The first-run guide collects the model provider, embedding model and deployment options.
Those settings are stored in `/var/apps/rayrag/var/rayrag.env` and are also editable from
the app settings (the App Center **Settings** page re-runs the wizard).

Upgrades and reinstalls preserve the existing environment file. After administrator
registration, change the password from the RayRAG profile page. App Center settings
keep the administrator-managed database credential.

New database clusters use SCRAM password authentication for local and TCP connections.

> Requirements: fnOS 1.1.3100 or newer; install the x86_64 package on x86 devices
> and the aarch64 package on ARM devices. The package bundles
> PostgreSQL 18.7, zvec and all runtime libraries it needs; it does not install a
> system database and does not require Docker.
>
> **CPU compatibility:** the x86_64 package bundles a baseline `libzvec_c_api.so`
> built for x86-64-v2 (SSE4.2/POPCNT) with runtime-dispatched AVX2/AVX-512 kernels,
> so zvec vector search works on CPUs without AVX2 such as Intel Celeron
> N5105/N5095/N6005 (Tremont). A `rayrag-json` no-zvec fallback is still included:
> the start script selects it on non-AVX2 CPUs only when the baseline library is
> absent (old packages) or when `RAYRAG_FPK_FORCE_JSON=1` is set to test the
> portable JSON vector index.

## Where the data lives

| Path | Content |
| --- | --- |
| `/vol1/@appshare/rayrag/pgdata` | PostgreSQL 18 cluster (the database itself) |
| `/vol1/@appshare/rayrag/data` | RayRAG JSON stores, uploads, vector data, environment file copy |
| `/var/apps/rayrag/var/` | runtime state: `rayrag.env`, PID files, logs |
| `/var/apps/rayrag/var/rayrag.log` | RayRAG server log |
| `/var/apps/rayrag/var/postgres.log` | PostgreSQL log |

The `rayrag` share (second column above) appears in the fnOS File Manager so backups are
simple: stop the app, back up the share, start the app again.

## Upgrade

Install the newer `.fpk` from the App Center the same way; the installer stops the old
version, keeps the data directory and PostgreSQL cluster, and starts the new version.
The version is shown on the app card.

## Uninstall

Uninstall from the App Center. The uninstaller stops both services. The `rayrag` share
under `/vol1/@appshare/rayrag` is kept so a later reinstall can reuse the data — delete it
manually if you want to remove everything.

## Build the FPK from source

You need: Rust (1.85+), `fnpack` (fnOS packaging CLI), `curl`, `unzip`, `tar`, `xz`,
`strip` and ImageMagick (only for regenerating icons).

```bash
# 1) fnpack (official CLI, linux-amd64)
curl -fL -o fnpack https://static2.fnnas.com/fnpack/fnpack-1.4.1-linux-amd64
chmod +x fnpack && sudo mv fnpack /usr/local/bin/fnpack

# 2) build the release binary once (PostgreSQL metadata + zvec backend)
cargo build --release --locked --features postgres-backend,zvec-backend

# 3) build the package; the script downloads the portable PostgreSQL 18.7
#    binaries from the Aliyun Maven mirror and bundles zvec automatically.
#    On x86_64 it uses the vendored x86-64-v2 baseline zvec library
#    (vendor/zvec-baseline/x86_64/libzvec_c_api.so) instead of the upstream
#    AVX2 prebuilt, and also builds a no-zvec rayrag-json fallback; set
#    RAYRAG_FPK_BUILD_JSON=0 to skip that extra build.
./fpk/build-fpk.sh
# -> dist/rayrag_<version>_x86_64.fpk

# ARM64 package: cross-compile the binary first (the PostgreSQL and zvec
# bundles are selected from RAYRAG_FPK_ARCH automatically).
RAYRAG_FPK_ARCH=aarch64 \
RAYRAG_FPK_BINARY="$PWD/target/aarch64-unknown-linux-gnu/release/rayrag" \
RAYRAG_ZVEC_LIB=/path/to/aarch64/libzvec_c_api.so \
  ./fpk/build-fpk.sh --skip-build
# -> dist/rayrag_<version>_aarch64.fpk
```

Cross-compiling needs the aarch64 Rust target, `gcc-aarch64-linux-gnu`, an
ARM64 OpenSSL development tree (`OPENSSL_INCLUDE_DIR` / `OPENSSL_LIB_DIR`) and
the aarch64 zvec prebuilt SDK. The script stamps `platform = arm` into the
staged manifest and verifies the ELF architecture instead of running the
native PostgreSQL smoke test.

The script is offline-friendly: pass `RAYRAG_FPK_PG_ARCHIVE=/path/postgres-linux-<arch>.txz`
when the NAS or build host already has the portable PostgreSQL archive cached, and
`RAYRAG_ZVEC_LIB=/path/libzvec_c_api.so` to bundle a different zvec build.
`RAYRAG_FPK_PG_URL` overrides the download mirror (default: Aliyun Maven, reachable in
mainland China).

### Package layout

```
fpk/
  manifest              app metadata (version is stamped by build-fpk.sh)
  ICON.PNG / ICON_256.PNG
  LICENSE
  config/privilege      runs as the dedicated package user
  config/resource       declares the "rayrag" data share
  cmd/main              start/stop/status (PostgreSQL + RayRAG)
  cmd/install_init ...  lifecycle scripts (install, upgrade, config, uninstall)
  cmd/rayrag-fpk-common shared helpers (paths, env file, DB + app lifecycle)
  wizard/install        PostgreSQL password prompt
  wizard/config         bootstrap database password before administrator registration
  app/ui/config         desktop/iframe entry on port 9395
  app/ui/images/        entry icons
  build-fpk.sh          reproducible build: release binary + static UI + libzvec + PostgreSQL
```

## Sign packages with a developer certificate

App Store review only accepts packages signed with the certificate the fnOS developer
platform issues for this app. Keep the private key on the build machine and never commit
it (`fpk/cert/` is git-ignored).

```bash
mkdir -p fpk/cert && chmod 700 fpk/cert
openssl req -new -newkey rsa:2048 -nodes \
  -keyout fpk/cert/developer.key -out fpk/cert/developer.csr \
  -subj "/CN=fnOS Development/O=fnOS/OU=P1"
```

Submit `fpk/cert/developer.csr` to the developer platform; it returns the signed
`developer.crt`. Import the pair once, then every `fnpack build` signs automatically:

```bash
cd fpk/cert && fnpack cert import -key ./developer.key -crt ./developer.crt
fnpack cert status   # shows the subject, issuer and expiry of the imported pair
```

`build-fpk.sh` passes `--nosign` unless you point it at the pair explicitly, so build
the signed package with:

```bash
RAYRAG_FNPACK_KEY=fpk/cert/developer.key \
RAYRAG_FNPACK_CERT=fpk/cert/developer.crt \
  ./fpk/build-fpk.sh
```

Unsigned builds are still fine for sideloading and GitHub releases, but App Store
review only accepts packages signed by the certificate issued for this app.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| Card opens but the page cannot connect | `/var/apps/rayrag/var/rayrag.log`; the actual port is in `/var/apps/rayrag/var/rayrag.env` (`RAYRAG_PORT`) and `/var/apps/rayrag/var/rayrag.port` (also in `rayrag-fpk.log`) |
| `RayRAG did not become ready on port 9395` | `rayrag-fpk.log` and `rayrag.log`. Port 9395 may be busy: RayRAG then automatically starts on the next free port (9396, 9397, ...) and updates the desktop entry link, `RAYRAG_PORT` and `rayrag.port`. Large data stores can also take several minutes to restore; the start script waits up to 15 minutes and stops any orphaned RayRAG process first |
| App stops right after start | `/var/apps/rayrag/var/postgres.log` (database permissions/ports) |
| Change the PostgreSQL password | Change the RayRAG administrator password in the profile page; before registration, use App Center Settings |
| Need a clean database | stop the app, delete `/vol1/@appshare/rayrag/pgdata`, reinstall the `.fpk` |

Lifecycle scripts log to `/var/apps/rayrag/var/rayrag-fpk.log`; the install log is
`/var/apps/rayrag/var/install.log`.
