# RayRAG

**English** · [简体中文](README.zh-CN.md)

**In one sentence: throw your documents (PDF / Word / Excel / PPT / images / web pages) at it, then ask questions in plain language and get answers grounded in those documents.**

- Written in **Rust**. It idles at **a few tens of MB of RAM** (RAGFlow needs ~1 GB to start).
- The UI and feature set follow the open-source project RAGFlow, but RayRAG needs **no** MySQL,
  Elasticsearch, Redis or MinIO: vectors live in [zvec](https://github.com/zvec-ai/zvec-rust),
  and local JSON state is mirrored into **PostgreSQL 18.7** as a recovery copy.
- **Optional Microsoft GraphRAG v3.3.0**: Light/Global/Local/DRIFT modes per knowledge base,
  exact hierarchical Leiden communities, persisted community-report/entity/relationship
  embeddings, grounded graph answers, and a built-in local NER/dependency-relation pass
  (English/Chinese, no model downloads) merged with LLM extraction.
- **Works on networks in mainland China**: container images, package mirrors and web search all
  use endpoints reachable from there.
- Ships with a **73-provider model catalog** — DeepSeek, Qwen, Zhipu, Moonshot, SiliconFlow,
  VolcEngine, Baichuan, … as well as local Ollama / vLLM / LM Studio / llama.cpp — with **71
  ready-to-add cards** on the `Model providers` page.
- No Docker? Run a single binary instead (pure Linux mode) — or install the packaged
  **native fnOS app (FPK)** on a 飞牛 NAS with one click.

---

## Table of contents

- [1. Up and running in five minutes](#1-up-and-running-in-five-minutes)
- [2. Open the web UI, first steps](#2-open-the-web-ui-first-steps)
- [3. Connect a model (what makes answers smart)](#3-connect-a-model-what-makes-answers-smart)
- [4. FAQ (read this first when something breaks)](#4-faq-read-this-first-when-something-breaks)
- [5. Day-2 operations: upgrade / backup / uninstall](#5-day-2-operations-upgrade--backup--uninstall)
- [6. No Docker: pure Linux install](#6-no-docker-pure-linux-install)
- [7. fnOS NAS app (FPK)](#7-fnos-nas-app-fpk)
- [8. What is inside](#8-what-is-inside)
- [9. More documentation](#9-more-documentation)

---

## 1. Up and running in five minutes

### Step 1 — make sure Docker is installed

Open a terminal and run:

```bash
docker compose version
```

- **You see a version** (e.g. `Docker Compose version v2.24.0`) → go to step 2.
- **Command not found** → install Docker first:
  - Windows / macOS: install [Docker Desktop](https://www.docker.com/products/docker-desktop/), then restart.
  - Linux: `curl -fsSL https://get.docker.com | sh`

> No Docker, or you would rather not use it? Jump to
> [section 6: pure Linux install](#6-no-docker-pure-linux-install).

### Step 2 — clone and run the one-command installer

```bash
git clone https://github.com/Junesgone/RayRAG.git
cd RayRAG
./install.sh
```

`install.sh` does everything else for you:

1. writes `.env` — the **bundled database starts with the `admin` role**; the first account you register becomes the administrator. That administrator password also becomes the PostgreSQL admin role password (the first registration and every later password change update both sides automatically; the rotated credential is kept in the state volume and the env file),
2. pulls base images and dependencies through **mirrors that work in mainland China**
   (the first run takes 5–15 minutes depending on your connection);
3. starts the database and the application and waits until the service is really healthy;
4. prints the URL and asks you to register the first administrator account.

When it finishes you will see something like:

```
============================================================
  RayRAG is up and running 🎉
------------------------------------------------------------
  Web UI   : http://192.168.1.10:9380
  Login    : the first account you register becomes the administrator (no preset password)
------------------------------------------------------------
  Logs     : docker compose logs -f rayrag
  Stop     : docker compose down
  Restart  : docker compose restart
============================================================
```

Open the Web UI, register with your email and chosen password, then complete the first-run guide.

If startup reports a damaged `pg_credentials.json`, restore the file from a trusted backup or repair its JSON `url` field using the database's current credentials, then restart. The file lives beside the configured static directory (in its parent state directory, never inside the HTTP-served tree). Keep its contents private.

### Useful flags

```bash
./install.sh --port 8080        # listen on another web port (default 9380)
./install.sh --global-mirror    # build against upstream mirrors instead of CN ones
./install.sh --no-build         # start without rebuilding the image
./install.sh --dry-run          # check everything and write .env, then stop
./install.sh --help             # all options
```

### Prefer doing it by hand? Three commands

```bash
cp .env.example .env
# Review the database connection settings in .env, then start.
# Register your administrator account in the Web UI after startup.
docker compose up -d --build
```

> **Where your settings live:** the `.env` file in this project folder. RayRAG mounts it
> into the container, so the first-login setup page (section 2) writes exactly the file
> you can open, edit and back up — one file, no hidden copy.

---

## 2. Open the web UI, first steps

1. **Open a browser** at `http://<your-host-ip>:9380` (locally:
   `http://127.0.0.1:9380`).

> **Running RAGFlow on the same machine?** RayRAG's default port, 9380, is also RAGFlow's, so the
> two cannot both hold it. Change one line in `.env` — `RAYRAG_PORT=9381` — and run
> `docker compose up -d` again; the command above prints the URL that is actually in use, and
> `docker compose port rayrag 8080` tells you the published port at any time.
2. **Register** with your email and a password of at least 12 characters. The first registered
   account becomes the administrator. Sign in and complete the first-run setup.
3. **Create a knowledge base**: left menu `Knowledge Base` → `Create knowledge base` →
   type a name → save.
4. **Upload documents**: open the knowledge base → `Files` tab → `+ Add file`, drop your
   PDF / Word / Excel / images → confirm.
5. **Parse**: tick the files → click `Parse` (the green play button) → wait for the status to
   become `DONE`. Large files take a while; the `Logs` tab shows progress.
6. **Ask questions**:
   - quick check: left menu `Search` → type a question → Enter, and you get the matching passages;
   - ChatGPT-style chat: left menu `Chat` → `Create chat assistant` → pick your knowledge base →
     start chatting.

Almost every button is bilingual (`English` / `简体中文`); switch it under your avatar → `Language`.

**First login already configures the important parts for you.** The opening page (`/setup`)
detects this host's CPU and memory, suggests how many documents to parse at once, and lists
the settings that matter — model endpoints, storage, resource limits, the search engine, and
the sign-up switch. Saving writes them to the project's `.env` and tells you which took
effect immediately and which need a restart. Everything there can also be set by environment
variable, exactly as in RAGFlow.

Two things make it quick to trust:

- **Values are filled in already.** Anything RayRAG would default to is shown and tagged
  `default`, so you read it and press Save; fields that have no safe default (a model
  endpoint, an API key, your database) stay empty rather than guessing an address for you.
- **The page and `.env` stay in step.** Edit `.env` in another window and the page picks the
  change up within seconds. If you have unsaved edits at that moment it asks before
  reloading, so nothing you typed is thrown away silently.

---

## 3. Connect a model (what makes answers smart)

**RayRAG works without any model**: parsing, chunking and keyword retrieval all run. But
*chat answers* and *vector semantic search* need one chat model and one embedding model.
RayRAG ships no models and is not tied to any vendor.

### 3.1 Through the web UI (recommended)

1. Avatar (top right) → **`Model providers`**
2. Under **Available models**, find your provider (e.g. `DeepSeek`) and click `Add` on its card.
3. Fill in:
   - **Instance name** — any label, e.g. `my-deepseek`
   - **API-Key** — the key from the provider's console
   - **Base-Url** — usually prefilled; only change it for a gateway or self-hosted endpoint
4. Click **`Verify`** to test connectivity, then **`Ok`**.
5. Back at the top of the page, **Set default models**: pick your new model as `LLM` and
   `Embedding` (`VLM`, `ASR`, `Rerank`, `TTS` are optional).

### 3.2 Not sure what a model can do? Let RayRAG look it up

Custom models (gateways, self-hosted servers, a provider RayRAG has never heard of) ask you
for facts you may not have at hand: does it support tool calls, how large is its context
window, what does it cost per million tokens. RayRAG can look those up for you.

1. In the model dialog, open **`List models` → `Add custom model`**.
2. Type the model name (for example `deepseek-flash`) and press **`Look up model info`**.
3. RayRAG consults the public model catalogue at
   [models.agent-one.dev](https://models.agent-one.dev/list) and shows what it found:
   the provider, the context window, capability tags (tool calls / reasoning / vision /
   structured output), and the published price per million tokens in and out.
4. The dialog fills in the fields you had left empty — model types, max tokens, tool-call
   support. Anything you typed yourself is kept until you press **`Use these values`**.

The same lookup is available when you add a whole provider: fill in the **API Base** in
**`+ Add Provider`** and press **`Look up provider`** — RayRAG recognises the endpoint,
fills in the provider id and name, and offers that provider's model names for the model box.
The answer is cached for a day, so lookups are instant and keep working even when the
catalogue is unreachable (you then simply see the last copy it had).

### 3.3 Popular providers

| Provider | Pick in RayRAG | Base-Url (usually prefilled) | Notes |
|---|---|---|---|
| DeepSeek | `DeepSeek` | `https://api.deepseek.com/v1` | `deepseek-flash` (V4.1) with built-in web search, URL reading and safety; legacy `deepseek-chat`/`deepseek-reasoner` still work. For the native Anthropic Messages API set the base to `https://api.deepseek.com/anthropic` with model `deepseek-flash` or `deepseek-v4-pro`; for the OpenAI Responses API use the full endpoint `https://api.deepseek.com/responses` |
| Alibaba Qwen | `Tongyi-Qianwen` | DashScope compatible endpoint | chat + embedding |
| SiliconFlow | `SILICONFLOW` | `https://api.siliconflow.cn/v1` | chat + embedding + rerank in one |
| Zhipu AI | `ZHIPU-AI` | `https://open.bigmodel.cn/api/paas/v4` | free tier available |
| Moonshot (Kimi) | `Moonshot` | `https://api.moonshot.cn/v1` | long context |
| VolcEngine (Doubao) | `VolcEngine` | endpoint from the console | create an inference endpoint first |
| Baidu Qianfan | `BaiduYiyan` | endpoint from the console | — |
| iFlytek Spark | `XunFei Spark` | — | — |
| Tencent Hunyuan | `Tencent Hunyuan` | — | — |
| Any OpenAI-compatible service | `OpenAI-API-Compatible` | your endpoint | gateways, proxies, self-hosted |

### 3.4 Local models on your own GPU (free, data never leaves the machine)

| Runtime | Pick in RayRAG | Default endpoint |
|---|---|---|
| Ollama | `Ollama` | `http://127.0.0.1:11434` |
| vLLM | `VLLM` | `http://127.0.0.1:8000/v1` |
| LM Studio | `LM-Studio` | `http://127.0.0.1:1234/v1` |
| llama.cpp (llama-server) | `OpenAI-API-Compatible` | `http://127.0.0.1:8080/v1` |
| Xinference | `Xinference` | `http://127.0.0.1:9997` |
| GPUStack | `GPUStack` | see your GPUStack dashboard |

> From inside Docker, a model server on the host is **not** `127.0.0.1`. Use
> `http://host.docker.internal:11434` (on Linux use the host's LAN IP, e.g.
> `http://192.168.1.10:11434`).

Local OpenAI-compatible endpoints (loopback, private/LAN IPs, single-label hostnames,
`.local`/`.lan`/`.home`/`.internal`) are called **without connection or total request timeouts**, so a
slow local GPU model can finish; public providers use a 10-second connection timeout and keep
the `RAYRAG_MODEL_TIMEOUT` budget (default 300 s). Set it lower only if your remote gateway should give up sooner.

### 3.5 Through environment variables (good for fleets)

Edit `.env`, then `docker compose up -d`:

```ini
LLM_API_BASE=http://192.168.1.10:8000/v1     # chat model
LLM_API_KEY=sk-xxxx
LLM_MODEL=Qwen3.5-9B-Q4_K_M.gguf

EMBED_API_BASE=http://192.168.1.10:8001/v1   # embedding model
EMBED_API_KEY=
EMBED_MODEL=Qwen3-Embedding-4B-Q4_K_M.gguf

RERANK_API_BASE=http://192.168.1.10:8002/v1  # reranker (optional)
RERANK_MODEL=bge-reranker-v2-m3
```

> **Important:** if the model server is not on the same machine as RayRAG, `127.0.0.1` will
> never work — use the real IP. The `System` page shows whether each link is healthy.

### 3.6 Use RayRAG from OpenAI-compatible apps

RayRAG exposes an OpenAI-compatible API that existing tools can call directly:

1. Avatar → **`API`** → **`Generate`** to create an API key.
2. Point the client at `http://<your-host-ip>:9380/v1` and send the key as the Bearer token.
3. Endpoints:
   - `POST /v1/chat/completions` — streaming SSE (`stream: true`, `stream_options.include_usage`),
     `tools`/`tool_choice` (a named `tool_choice` must exist in `tools`), assistant `tool_calls` and `role=tool` messages, string or
     content-part arrays. `model` accepts a selector from `/v1/models`
     (`model@instance@provider`; the shorter `model@provider` form uses the `default` instance);
     the virtual id `rayrag-v1` or the literal `model` uses the
     tenant default chat model. In a pure-environment deployment without tenant chat models,
     any label falls back to the `LLM_*` environment model.
   - `POST /v1/embeddings` — string or array `input`, `encoding_format` `float` (default) or
     `base64`; omit `model` to use the default embedding model.
   - `POST /v1/rerank` — `query`, `documents` and optional `top_n`; returns `index`,
     `relevance_score`, and provider-reported `usage` when available.
   - `GET /v1/models` — the tenant's chat model selectors (including factory models for
     instances added with an empty model list) plus the virtual `rayrag-v1` id.
4. Errors use the OpenAI `{ "error": { "message", "type", "param", "code" } }` envelope with
   matching HTTP status codes.

```bash
curl http://<your-host>:9380/v1/chat/completions \
  -H "Authorization: Bearer <api-key>" -H "Content-Type: application/json" \
  -d '{"model":"rayrag-v1","messages":[{"role":"user","content":"Summarise the manual"}]}'
```

Compatible with OpenAI SDKs, LangChain, OpenWebUI and Dify.

`POST /api/v1/chat/completions` is a different, guide-shaped endpoint (three RAG modes,
`{code,message,data}` envelope); use the unversioned `/v1/...` paths for OpenAI clients.

---

## 4. FAQ (read this first when something breaks)

**Q1 — `install.sh` says `docker: command not found`, or `docker compose` is unknown.**
Install Docker (step 1). On Linux also make sure your user is in the `docker` group:
`sudo usermod -aG docker $USER`, then log out and back in.

**Q2 — port 9380 is already in use.**
Pick another port: `./install.sh --port 8080`. Already deployed? Change `RAYRAG_PORT` in `.env`
and run `docker compose up -d`.

**Q3 — are there password rules?**
Choose a password of at least **12 characters** when registering or changing your password.
There is no preset admin account: the first account registered in the browser becomes the
administrator.

**Q4 — I forgot the login password.**
Use **Forgot password** on the login page and follow the verification-code flow (image captcha →
code → new password). The response says where the code went. With SMTP configured
(`EMAIL_SMTP_HOST`/`EMAIL_SMTP_SERVER`, `EMAIL_SENDER`, `EMAIL_SMTP_USERNAME`,
`EMAIL_SMTP_PASSWORD`) the code is emailed; otherwise it stays only in the private
`password_reset.json` beside the static directory (mode 0600) and is never written to
server logs. While signed in, use
avatar → `Profile` → `Password`. An administrator can also reset another account's password
from user management.

**Q4b — how do I change the database credentials?**
Before the first startup, configure `RAYRAG_POSTGRES_USER` and `RAYRAG_POSTGRES_PASSWORD`
in `.env`. After deployment, change the RayRAG administrator password through the profile page
to rotate the database role password and save the updated connection settings automatically.
The PostgreSQL role name stays at the configured value. A failed rotation returns repair guidance.

**Q5 — builds or image pulls are slow.**
CN mirrors are already the default (DaoCloud images, Tsinghua apt, a CN crates mirror).
If it is still slow, force the CN profile:
```bash
RAYRAG_MIRROR_PROFILE=cn docker compose build rayrag
```

**Q6 — chat says it found nothing.**
Check in order: ① are the documents `DONE` (see the `Files` tab); ② is an embedding model
selected under `Set default models`; ③ does the `System` page report the embedding link healthy?

**Q7 — where is my data?**
Entirely in Docker volumes: `rayrag-state` (files and business data), `rayrag-zvec-data`
(vector index), `rayrag-postgres-data` (database). Nothing is sent to a third party.

**Q8 — can it handle images and scanned PDFs?**
New knowledge bases use the embedded Rust Docling converter (docling.rs 2.117.3) as the default layout parser. The
default build needs no Python, ONNX Runtime or model download for text-layer PDFs and
Office/HTML/Markdown/email documents; scanned/image-only PDFs return a clear error. Building with
the optional `docling-ml` Cargo feature enables Docling's full layout/TableFormer/OCR pipeline;
that build downloads ONNX Runtime at build time and needs Docling ONNX models at runtime (not
shipped with the default image or FPK package; look under `.models/` or set
`DOCLING_RS_MODELS_DIR`). If the layout model is missing, local conversion warns and falls back
to the text-layer-only PDF path. A stock install that needs full ML parsing can point
`DOCLING_SERVER_URL` at a docling-serve instance instead. Scanned PDFs and images additionally
need an OCR / vision model configured (`OCR` tab, or a `VLM` default model). Mainland-China OCR
options include PaddleOCR, MinerU, SoMark, OpenDataLoader, a remote Docling service and OXR, or a
local vision model. Knowledge bases impose no file-count cap; uploads follow `MAX_CONTENT_LENGTH`
(1 GiB default — set `RAYRAG_MAX_UPLOAD_BYTES=0` to remove the per-file/request limit), and the
host's disk and available memory are the practical bound.

**Q9 — why is my reranker unavailable?**
If the GPU is fully occupied by the chat model, the reranker cannot load. Move it to another
machine/port, or simply leave `Rerank` unset under `Set default models` — retrieval still works,
just without reranking.

**Q10 — how do I know the service is really healthy?**
```bash
docker compose ps                      # both services should say healthy
curl http://127.0.0.1:9380/api/v1/system/healthz
# {"code":0,"data":{"status":"healthy","postgres":"healthy","zvec":"healthy",...}}
```

**Q11 — no Docker at all?**
See the next section.

**Q12 — Windows / macOS?**
Docker mode runs on both (arm64 / Apple Silicon included). The bare-metal binary is Linux-only.

---

## 4b. Artifact / navigation generation produces nothing

If "Build navigation tree" or the artifact **Generate** button reports
`extracts: 0` / `failed: n` instead of pages, the usual cause is the **chat model endpoint**, not the
dataset. Check it in this order:

1. **Is the endpoint actually running?** From the host:
   `curl -s -o /dev/null -w '%{http_code}\n' "$LLM_API_BASE/models"` — `000` means nothing is
   listening. RayRAG logs `wiki_gen_json: the chat call failed error=error sending request for url (…)` and reports the run as failed instead of pretending the dataset was empty.
2. **Is it reachable from inside the container?** A service on the machine running RayRAG is **not**
   `127.0.0.1` from inside the container; use the docker gateway address
   (`docker compose exec rayrag ip route` shows it). The embedding endpoint answering `200` proves the
   path works — if it does and the chat endpoint does not, the chat service is simply down.
3. **Do not point `LLM_API_BASE` at the embedding port.** An embedding server will happily answer
   `/v1/chat/completions` with HTTP 200 and return nonsense (`systemsystemsystem…`), so the failure
   looks like "the model produced no entities" instead of "wrong model". `EMBED_API_BASE` is for
   embeddings, `LLM_API_BASE` for chat.

Then re-run the compile; `extracts > 0` proves the model is really being used.

---

## 5. Day-2 operations: upgrade / backup / uninstall

```bash
# upgrade
git pull
./install.sh                     # rebuild and start

# logs (first thing to check)
docker compose logs -f rayrag

# stop / start
docker compose stop
docker compose start

# backup the data volume into the current directory
docker run --rm -v rayrag-state:/data -v "$PWD":/backup alpine \
  tar czf /backup/rayrag-backup-$(date +%F).tar.gz -C /data .

# uninstall (keep data)
docker compose down

# uninstall and delete everything (irreversible!)
docker compose down -v
```

### Release versioning

RayRAG publishes small `0.x.y` releases, each with a matching GitHub release, so upgrade notes
always identify the exact code you are running. `1.0.0` is reserved until the maintainer
explicitly approves it; do not expect an automatic jump to `1.0.0`. Upgrading within the `0.x`
line keeps the existing data volume and configuration.

---

## 6. No Docker: pure Linux install

You need three things: **Rust 1.101+**, a **PostgreSQL 18.7** and the **zvec shared library**.
Add Ghostscript (`gs`) for scanned-PDF page rendering and figure crops.

```bash
# 1) Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# 2) build (PostgreSQL metadata + the native zvec vector backend — both default)
#    ZVEC_LIB_DIR points at the folder holding libzvec_c_api.so and TARGET
export ZVEC_LIB_DIR="$HOME/.local/lib/zvec/0.9.0"   # matches the zvec-rust v0.9.0 pin
cargo build --release --locked

# 3) configure
export RAYRAG_POSTGRES_URL='postgresql://your-db-role:your-db-password@127.0.0.1:5432/rayrag'
# Register the first administrator through the Web UI after startup.

# 4) run — flag first, then RAYRAG_PORT from .env, then 9380
./target/release/rayrag serve --port 9380
```

`serve` also reads `RAYRAG_PORT` and `RAYRAG_STATIC_DIR` from the environment, including the `.env`
file at the project root. On a machine where RAGFlow already occupies 9380, put `RAYRAG_PORT=9398`
in `.env` and run `./target/release/rayrag serve` with **no arguments**. Precedence is
**`--port` > `.env` `RAYRAG_PORT` > 9380**.

Running it also needs `libzvec_c_api.so` to be findable. Building with `ZVEC_LIB_DIR` bakes that
directory into the binary's runpath (`readelf -d target/release/rayrag | grep RUNPATH` shows it), so
no `LD_LIBRARY_PATH` is needed afterwards; if you build without it, or move the library, you will see
`error while loading shared libraries: libzvec_c_api.so` — re-export `ZVEC_LIB_DIR` pointing at the
0.9.0 library directory and rebuild, or run with `LD_LIBRARY_PATH=/path/to/zvec/lib`.

`postgres-backend` and `zvec-backend` are the crate's default features, so the command above already
builds the shipped configuration and the binaries use **zvec** unless asked otherwise: point it at a
data directory with `RAYRAG_ZVEC_DIR=/var/lib/rayrag/zvec` (default `./zvec-data`). The resolved
`ZVEC_LIB_DIR` is baked into the binary's runpath, so no `LD_LIBRARY_PATH` is needed to run it. For an
environment without the native library, `cargo build --release --locked --no-default-features --features postgres-backend` keeps the portable JSON index (`RAYRAG_VECTOR_BACKEND=json`).

> Full environment reference, deployment and private-deployment notes:
> [`docs/advanced.md`](docs/advanced.md).

---

## 7. fnOS NAS app (FPK)

On a 飞牛 fnOS NAS you can install RayRAG as a normal App Center application instead of
running Docker yourself. The package bundles the Rust server, PostgreSQL 18.7, zvec and
every runtime library it needs, and registers a desktop icon.

1. Download `rayrag_<version>_x86_64.fpk` (x86 devices) or `rayrag_<version>_aarch64.fpk`
   (ARM devices) from the [Releases](https://github.com/Junesgone/RayRAG/releases) page.
2. App Center → **Manual install** → choose the `.fpk` and confirm.
3. Accept the wizard (the bundled PostgreSQL password defaults to `admin`), then open the app
   icon and **register the first account** (it becomes the administrator).
4. The app listens on port **9395** by default (not 9380); if that port is busy it takes the next
   free port and records `RAYRAG_PORT` in the app's runtime `rayrag.env`
   (usually `/var/apps/rayrag/var/rayrag.env`).

The database and user data live in the `rayrag` share on the volume you pick, so backups
are a file-manager copy. An FPK install also needs `ffmpeg` and Ghostscript (`gs`) on `PATH`
for video descriptions and local PDF page rendering (set `RAYRAG_GS_BIN` if `gs` is elsewhere).
Build your own package with `./fpk/build-fpk.sh`; details are in [`fpk/README.md`](fpk/README.md)
(the x86_64 package includes a baseline zvec library and a no-zvec fallback; the aarch64
package is built with `RAYRAG_FPK_ARCH=aarch64`). The default portable-PostgreSQL download
uses the Aliyun Maven mirror, reachable in mainland China.

**CPU compatibility:** the x86_64 package and Docker image bundle a baseline zvec
library built for x86-64-v2 (SSE4.2/POPCNT) with runtime-dispatched AVX2/AVX-512
kernels, so zvec vector search works on CPUs without AVX2 as well (for example
Intel Celeron N5105/N5095/N6005). A no-zvec `rayrag-json` binary is still bundled:
the FPK start script and Docker entrypoint select it automatically when a
non-AVX2 CPU is paired with a package that lacks the baseline library, or when
`RAYRAG_FPK_FORCE_JSON=1` / `RAYRAG_FORCE_JSON=1` forces the portable JSON vector
index (useful when troubleshooting zvec compatibility).

---

## 8. What is inside

| Page | What you can do |
|---|---|
| `Knowledge Base` | create KBs, upload/parse documents, inspect and edit chunks, knowledge graph, retrieval test, logs |
| `Chat` | create assistants, streaming answers, citations, conversation management |
| `Search` | multi-KB retrieval, reranking, related-question suggestions |
| `Agent` | visual canvas: retrieval, web search, code execution, branches, loops — each agent keeps a run log you can search, sort and export as CSV |
| `Files` | one place for every uploaded file |
| `Skills` | skill index configuration and search |
| `Memories` | long-term memory (write and recall) |
| `Model providers` | 73-provider model catalog, 71 ready-to-add cards (hosted, local runtimes, OCR services), default-model settings |
| `Data sources` | sync from 40 sources (S3, Notion, Yuque, Feishu, GitLab, WebDAV, …) |
| `Chat channels` | manage bot credentials for the bundled chat adapters (Telegram, Discord, Feishu, DingTalk, WeCom, QQ, LINE, WhatsApp, generic webhook) and bind bots to Agent canvases for replies |
| `System` / `Admin` | health, users and teams, permissions, monitoring |
| `API` | OpenAI-compatible `/v1/chat/completions`, `/v1/embeddings`, `/v1/rerank`, `/v1/models` — drop-in for LangChain, OpenWebUI, Dify |

**Stack**: Rust (Axum + Tokio) · zvec vector store · PostgreSQL 18.7 · single binary.

**Relationship to RAGFlow**: page hierarchy, buttons and interactions track RAGFlow v0.27.2;
the parsing pipeline is rewritten in Rust; MySQL / Elasticsearch / Redis / MinIO are replaced by
PostgreSQL + zvec, which makes deployment much lighter.

---

### Document formats and parsing settings

- **Default layout parser:** new knowledge bases use the embedded Rust Docling converter (docling.rs 2.117.3, `layout_recognize=Docling`). The default build handles DOCX, XLSX, PPTX, HTML, Markdown, email and text-layer PDFs without Python, PyTorch, ONNX Runtime or model downloads; scanned/image-only PDFs return a clear error instead of empty text. The optional `docling-ml` Cargo feature (`cargo build --release --locked --features postgres-backend,zvec-backend,docling-ml`) enables Docling's full layout/TableFormer/OCR pipeline; it downloads ONNX Runtime at build time (`cdn.pyke.io`) and needs Docling ONNX models at runtime (about 311 MB for the int8 layout + fp16 TableFormer/OCR set, or about 468 MB in full precision, not shipped with the repo, default image or FPK), resolved from `.models/` in the working directory, `DOCLING_RS_MODELS_DIR`, or the executable directory; run 内部辅助脚本 to download and SHA-256-verify the pinned set (stage selection, `--mirror cn`, cache, `--dry-run`, `--verify-only`, `--offline`; optional CodeFormulaV2 adds about 778 MB int8 or about 1.3 GB fp32; options and offline/Docker/FPK workflows are documented in `scripts/docling-models.md`). If the layout model is missing, it logs a warning and falls back to the text-layer-only PDF path; missing TableFormer/OCR stages only degrade those stages. `DOCLING_LAYOUT_ONNX`, `DOCLING_TABLEFORMER_ENCODER/DECODER/BBOX`, `DOCLING_OCR_DET_ONNX/REC_ONNX/DICT/TEXTLINE_ORI_ONNX` and `DOCLING_CODE_FORMULA_DIR` override individual files/directories. A stock install that needs full ML parsing can point `DOCLING_SERVER_URL` at a docling-serve instance; for Docker, build with `--build-arg RAYRAG_DOCLING_ML=1` (or add `docling-ml` to `RAYRAG_FEATURES`; the build needs `cdn.pyke.io` unless an ONNX Runtime cache is pre-seeded) and mount the models at `/app/.models` or point `DOCLING_RS_MODELS_DIR` at the mounted directory; for FPK, set `RAYRAG_FPK_DOCLING_ML=1` (optionally `RAYRAG_FPK_DOCLING_MODELS=/path/to/.models` to bundle a verified model tree).
- **Parser methods (chunk methods):** dataset settings offer General (naive), Book, Email, Laws, Manual, One, Paper, Picture, Presentation, Q&A, Table, Tag and Resume (the API also accepts `knowledge_graph` and `audio`). Structured methods organise the extracted text into headings, Q&A pairs, table rows, tag pairs or resume fields; Resume uses deterministic bilingual regex extraction and produces field-group chunks (basic info, education, skills, work history), and the pipeline also offers an optional LLM extraction path (with regex fallback and warning logs; not yet auto-wired into the production ingestion flow). Unknown methods fall back to the General (naive) chunker.
- **PDF text layer and local OCR:** the built-in PDF parser extracts the text layer, outlines, nested Form text and CMap/CID-mapped fonts. Pages that contain only images, or a mix of text and images (hybrid pages), are rendered locally with Ghostscript (216 DPI) and sent to the configured OCR client (`RAYRAG_OCR_PROVIDER`, for example PaddleOCR, DeepSeek OCR or an OCR proxy); text-layer glyphs are clipped from the rendered image before OCR and the OCR text is merged with the text layer. Without an OCR client the page reports its page number and setup steps; alternatively select a PDF layout backend (`PaddleOCR`, `MinerU`, `Mistral OCR`, `SoMark`, `OpenDataLoader`, `MonkeyOCRv2`, `Docling` or `OXR`) in the dataset parser settings and configure its endpoint and credentials.
- **Built-in PDF layout (no layout model needed):** when no layout-capable backend is selected, the positioned text layer derives tables from aligned multi-cell rows and figures from captioned or large image regions, emitting typed table/figure sections with position tags; PDFs without detectable structure keep the positioned-text output. Local page rendering is batched (8 pages per batch) with a default 1000-page limit per render and a 512 MiB cumulative PNG budget per document (`RAYRAG_PDF_RENDER_BUDGET_BYTES`), and runs on the blocking pool, so memory stays bounded on large scans.
- **Tag sets:** a knowledge base using the `Tag` method is a tag set of description–tag pairs (XLSX/CSV/TXT). Other knowledge bases reference it with `parser_config.tag_kb_ids`; parsing writes `tag_feas`, and chat/search labels the query with the same tag set to boost matching chunks (`topn_tags`, chat default 3). Set `RAYRAG_CHAT_TAG_KB_IDS` / `RAYRAG_CHAT_TOPN_TAGS` for chat defaults, and manage tags from the knowledge base's Tags view or `GET/DELETE/PUT /api/v1/datasets/{id}/tags`.
- **Ghostscript:** local PDF page rendering (scanned-page OCR, figure/table crops) needs Ghostscript (`gs`). The Docker image ships it; a bare Linux or FPK install needs it on `PATH` (for example `apt-get install ghostscript`) or `RAYRAG_GS_BIN` pointing at the `gs` executable. `RAYRAG_GS_CMAP_DIR` overrides the CMap resource directory (defaults to the Ghostscript installation's `Resource/CMap`).
- **Images:** JPG/JPEG/PNG/WebP/GIF/BMP/TIFF need a working OCR client or a tenant default image-to-text model with image-input support, API base URL and credentials. BMP/TIFF are converted to PNG for vision requests with bounded decoding; valid small images are not skipped by file size. Missing clients, failed requests and empty output produce actionable errors instead of metadata-only chunks. The standalone `picture` parser also extracts image text and returns setup guidance when recognition is unavailable.
- **SVG:** parsing extracts text elements only. For path-only or outlined text images, export PNG/JPEG and configure OCR or an image-to-text model; marker-only SVG output is rejected.
- **OCR and PDF layout providers:** `RAYRAG_OCR_PROVIDER=proxy` + `RAYRAG_OCR_BASE_URL`; `paddleocr` + `PADDLEOCR_BASE_URL`/`PADDLEOCR_ACCESS_TOKEN`/`PADDLEOCR_ALGORITHM`; `deepseek` + `RAYRAG_OCR_BASE_URL`/`RAYRAG_OCR_API_KEY`; `opendataloader` + `OPENDATALOADER_*`; or a PDF layout backend. OXR requires `OXR_BASE_URL` (and `OXR_API_KEY` when authentication is required). SoMark uses `SOMARK_BASE_URL`/`SOMARK_API_KEY`; Mistral OCR uses `MISTRAL_OCR_API_KEY`/`MISTRAL_OCR_BASE_URL`/`MISTRAL_OCR_MODEL`; MinerU uses `MINERU_APISERVER`, `MINERU_API_KEY` when authentication is required, `MINERU_BACKEND` (`pipeline`, `vlm-engine`, `hybrid-engine`, `vlm-http-client`, `hybrid-http-client`; legacy backend names are also accepted) and `MINERU_SERVER_URL` for the two HTTP model backends. Restart the server after environment changes and reparse. External PDF parsing failures include the provider name and configuration checks.
- **Vision timeouts:** local/LAN vision endpoints have no connection or total request timeout; public endpoints use a 10-second connection timeout and `RAYRAG_MODEL_TIMEOUT`. Response-size limits still apply.
- **PDF details:** pages with drawn image/Form content and no extracted text report their page number; nested PDF Forms are extracted with local fonts and coordinates, and broken or cyclic references report the page and resource name; single-quote and double-quote text operations retain line spacing and character/word spacing; unreadable page or font mapping streams fail with the page number, font name and repair guidance.
- **Office, CSV and text:** legacy DOC must be converted to DOCX; legacy XLS workbooks are read natively through calamine; CSV, XLS and XLSX include rows beyond 1000 and all worksheets, readable datetime strings, True/False booleans, and CSV read failures include UTF-8 repair guidance. Damaged or encrypted Office/PDF files report the file name, underlying error and repair steps. YAML/YML, TOML and EML are accepted as text documents; Office formats are DOCX/XLSX/XLS/PPTX. CLI `parse` loads environment clients, not the web tenant's vision model.
- **Audio:** requires `RAYRAG_ASR_API_BASE` and `RAYRAG_ASR_MODEL`, plus `RAYRAG_ASR_API_KEY` when authentication is required; the endpoint must support `/audio/transcriptions`. Missing clients, request errors and empty transcriptions fail with configuration guidance instead of indexing audio metadata.
- **Video:** `.mp4`, `.mov`, `.avi`, `.flv`, `.mpeg`, `.mpg`, `.webm`, `.wmv`, `.3gp`, `.3gpp`, `.mkv` are described by the default vision model: three frames (10% / 50% / 90% of the duration) are extracted with `ffmpeg`/`ffprobe` and summarized in one request. Set `parser_config.video_prompt` to customize the prompt; the Docker image ships `ffmpeg`, while a bare host or FPK install needs it on `PATH` (missing binaries fail with install guidance).

### Data sources: WebDAV and local folders

Add a **Data source** from the data-source page; WebDAV and local-folder sources sync
recursively under the configured target and keep the exact file bytes. Re-running a sync
is idempotent for unchanged files: a document with the same name and content hash is
counted as `unchanged` instead of being uploaded again. One batch is capped by
`RAYRAG_CONNECTOR_BATCH_LIMIT_BYTES` (by default a quarter of currently available memory),
and the data source's timeout setting bounds the whole connector run.

WebDAV over HTTPS from a local-network host (private IP, single-label hostname or a
`.local`/`.lan`/`.home`/`.internal` suffix) accepts a NAS self-signed certificate; public
hostnames keep normal certificate verification. Set `RAYRAG_WEBDAV_ALLOW_INSECURE_TLS=1`
to allow a self-signed certificate for any other host.

### Chat channels

The settings sidebar's **Chat channels** page (`/user-setting/chat-channel`) stores bot
credentials for the bundled adapters: Telegram, Discord, Feishu, DingTalk, WeCom, QQ, LINE,
WhatsApp and a generic webhook. Enabled bots start with the service (from the page or
`RAYRAG_CHANNELS_CONFIG` / per-platform environment variables), and platform callbacks are
accepted under `/api/v1/channels/...` (the adapters perform the platform checks they support).
Each bot can be bound to an **Agent** canvas (`agent_id`, or `chat_id` naming an agent);
inbound messages run that agent and the answer is sent back over the same chat. Bots without an
explicit target use the built-in `default` agent when an LLM is configured and otherwise reply
with a clear "not connected" message; see [`docs/advanced.md`](docs/advanced.md) for routing,
the WhatsApp gateway and configuration details.

## 9. More documentation

| Document | Content |
|---|---|
| [`README.zh-CN.md`](README.zh-CN.md) | this README in Chinese |
| [`docs/advanced.md`](docs/advanced.md) | architecture, key environment variables and defaults, password/TLS, Agent canvas executor, parser integrations |
| [`docs/providers-cn.md`](docs/providers-cn.md) | mainland-China model endpoints, connectors and search sources |
| [`.env.example`](.env.example) | complete configuration template with comments and defaults |
| [`CHANGELOG.md`](CHANGELOG.md) | release history |
| [`NOTICE`](NOTICE) | upstream attribution and third-party assets |

---

## License

Apache License 2.0 — see [`LICENSE`](LICENSE).
