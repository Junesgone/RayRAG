# RayRAG

[English](README.md) · **简体中文**

**一句话：把你的一堆文档（PDF / Word / Excel / PPT / 图片 / 网页）丢进去，就能用大白话提问，它从你的文档里找答案。**

- 用 **Rust** 写，启动后只占 **几十 MB 内存**（RAGFlow 启动约 1 GB）。
- 界面和功能对标开源项目 RAGFlow，但**不需要** MySQL、Elasticsearch、Redis、MinIO：
  向量库用 [zvec](https://github.com/zvec-ai/zvec-rust)，状态以本地 JSON 为运行真源并镜像到 **PostgreSQL 18.7**。
- 全程**国内网络可用**：镜像、依赖源、联网搜索都用国内可达的地址。
- **可选 Microsoft GraphRAG v3.3.0**：每个知识库可选 Light/Global/Local/DRIFT，
  精确 hierarchical Leiden 社区、持久化社区报告/实体/关系向量，并提供有依据的图谱问答；
  内置本地 NER/依存关系抽取（中英文，无需下载模型）并与 LLM 抽取结果合并去重。
- 内置 **73 家模型提供商目录**（DeepSeek、通义千问、智谱、月之暗面、硅基流动、豆包、百川……）
  以及本机跑的 Ollama / vLLM / LM Studio / llama.cpp；`Model providers` 页面提供 **71 张可直接添加的卡片**。
- 不想用 Docker 也行：直接跑一个二进制文件（纯 Linux 模式），或在飞牛 fnOS 上安装打包的**原生 FPK 应用**。

---

## 目录

- [1. 五分钟跑起来（傻瓜式）](#1-五分钟跑起来傻瓜式)
- [2. 打开网页，第一次使用](#2-打开网页第一次使用)
- [3. 接入大模型（让问答变聪明）](#3-接入大模型让问答变聪明)
- [4. 常见问题（遇到问题先看这里）](#4-常见问题遇到问题先看这里)
- [5. 日常维护：升级 / 备份 / 卸载](#5-日常维护升级--备份--卸载)
- [6. 不用 Docker：纯 Linux 安装](#6-不用-docker纯-linux-安装)
- [7. 飞牛 fnOS 应用（FPK）](#7-飞牛-fnos-应用fpk)
- [8. 这个项目有什么](#8-这个项目有什么)
- [9. 更多文档](#9-更多文档)

---

## 1. 五分钟跑起来（傻瓜式）

### 第一步：确认电脑上装了 Docker

打开终端（命令行），输入：

```bash
docker compose version
```

- **看到版本号**（例如 `Docker Compose version v2.24.0`）→ 继续下一步。
- **提示 command not found** → 先装 Docker：
  - Windows / macOS：装 [Docker Desktop](https://www.docker.com/products/docker-desktop/)，装完重启。
  - Linux：`curl -fsSL https://get.docker.com | sh`

> 没装 Docker、或者不想用 Docker？直接跳到 [第 6 节：纯 Linux 安装](#6-不用-docker纯-linux-安装)。

### 第二步：下载并一键部署

```bash
git clone https://github.com/Junesgone/RayRAG.git
cd RayRAG
./install.sh
```

`install.sh` 会自动帮你做完剩下的事：

1. 生成配置文件 `.env`——**数据库初始角色为 `admin`**；**第一个注册的账号自动成为管理员**（之后随时可改），该管理员密码同时同步为 PostgreSQL admin 角色密码（首次注册与之后的每次改密都会自动同步，轮换后的凭据保存在状态卷与 env 文件中）；
2. 用**国内镜像源**拉取基础镜像、下载依赖（首次约 5～15 分钟，取决于网速）；
3. 启动数据库和应用，并等待服务真正健康；
4. 在屏幕上打印访问地址；第一个注册的账号自动成为管理员。

如果启动提示 `pg_credentials.json` 损坏，请从可信备份恢复该文件，或将其中 JSON 的 `url` 字段修复为数据库当前有效的连接凭据，再重启。文件位于配置的 static 目录的父级状态目录中（不在 HTTP 静态目录内），请妥善保管其中的密码。

跑完后你会看到类似这样的提示（脚本会跟随系统语言，英文环境输出英文）：

```
============================================================
  RayRAG 已经跑起来了 🎉
------------------------------------------------------------
  网页地址 : http://192.168.1.10:9380
  本机访问 : http://127.0.0.1:9380
  登录账号 : 第一个注册的账号自动成为管理员（不再预置 admin 密码）
------------------------------------------------------------
  查看日志 : docker compose logs -f rayrag
  停止服务 : docker compose down
  重启服务 : docker compose restart
============================================================
```

> **重要：第一个注册的账号自动成为管理员，不再预置管理员密码。**

### 常用参数（可选）

```bash
./install.sh --port 8080        # 换一个网页端口（默认 9380）
./install.sh --global-mirror    # 构建时直连国外源（国内一般不需要）
./install.sh --no-build         # 只启动，不重新构建镜像
./install.sh --dry-run          # 只做检查和生成 .env，不构建不启动
./install.sh --help             # 看全部参数
```

### 不想用脚本？手动三条命令也行

```bash
cp .env.example .env
# 确认 .env 中的数据库连接配置后启动，在网页中注册首个管理员账号。
docker compose up -d --build
```

---

## 2. 打开网页，第一次使用

1. **打开浏览器**，访问 `http://你的主机IP:9380`
   （本机就是 `http://127.0.0.1:9380`）。
2. **注册**：填写邮箱和至少 12 位的密码，第一个注册的账号自动成为管理员；登录后完成首次配置引导。
3. **建知识库**：左侧菜单 `Knowledge Base` → `Create knowledge base` → 填名字 → 保存。
4. **传文档**：进入刚建的知识库 → `Files` 页签 → `+ Add file` 拖入 PDF/Word/Excel/图片 → 确定。
5. **解析**：勾选文件 → 点 `Parse`（绿色播放按钮）→ 等状态变成 `DONE`。
   > 大文件解析慢是正常的，可以在 `Logs` 页签看进度。
6. **开始提问**：
   - 想快速试：左侧 `Search` → 输入问题 → 回车，会列出命中的原文片段；
   - 想要 ChatGPT 式问答：左侧 `Chat` → `Create chat assistant` → 选知识库 → 开始对话。

界面上几乎所有按钮都做了**中文/英文双语**，右上角头像 → `Language` 可切换。

**首次登录已经帮你配好重要设置。** 打开引导页（`/setup`）会检测本机 CPU 与内存，建议同时解析的文档数，并列出真正要紧的设置——模型端点、存储、资源上限、搜索引擎与注册开关。保存后会写回项目的 `.env`，并说明哪些立即生效、哪些需要重启。这些设置也都可以直接用环境变量完成，与 RAGFlow 完全一致。

两点让你用得放心：

- **能填的已经填好。** RayRAG 有默认值的项会显示并标注 `default`，你读一遍点保存即可；没有安全默认值的项（模型端点、API Key、数据库）保持为空，不会替你猜一个地址。
- **页面和 `.env` 保持同步。** 在另一个窗口编辑 `.env`，页面会在几秒内感知；如果此时你有未保存的修改，会先询问再刷新，不会悄悄丢掉你输入的内容。

---

## 3. 接入大模型（让问答变聪明）

**不接模型也能用**：文档解析、分块、关键词检索都能跑；但"对话回答"和"向量语义检索"
必须要有一个大模型和一个向量模型。RayRAG **不自带模型**，也不绑定任何一家厂商。

### 3.1 在网页上接（推荐，最简单）

1. 右上角头像 → **`Model providers`**（模型供应商）
2. 在 **Available models** 里找到你要用的厂商（例如 `DeepSeek`），点卡片上的 `Add`
3. 填三样东西：
   - **Instance name**：随便起个名，例如 `my-deepseek`
   - **API-Key**：在厂商控制台申请的 key
   - **Base-Url**：一般不用改，除非你用中转/自建服务
4. 点 **`Verify`** 测试连通 → 通过后点 **`Ok`**
5. 回到页面顶部 **Set default models**，把 `Chat model` / `Embedding model` 选成刚添加的模型
   （`Rerank model`、`Vision model`、`OCR`、`TTS`/`ASR` 按需选）

### 3.2 不知道模型支持什么？让 RayRAG 帮你查

自定义模型（网关、自建服务、RayRAG 没见过的厂商）需要填一些你可能手头没有的信息：支不支持工具调用、上下文窗口多大、每百万 token 多少钱。RayRAG 可以帮你查。

1. 在模型对话框里打开 **`List models` → `Add custom model`**。
2. 输入模型名（例如 `deepseek-flash`），点 **`Look up model info`**。
3. RayRAG 会查询公开模型目录 [models.agent-one.dev](https://models.agent-one.dev/list) 并展示查到的信息：提供商、上下文窗口、能力标签（工具调用 / 推理 / 视觉 / 结构化输出），以及公开的每百万 token 输入/输出价格。
4. 对话框会补全你留空的字段——模型类型、最大 token、工具调用支持。你手动填写的值会保留，直到点击 **`Use these values`**。

添加整个提供商时也能用：在 **`+ Add Provider`** 里填入 **API Base** 后点 **`Look up provider`**，RayRAG 会识别该端点、补全提供商 id 与名称，并给出该提供商的模型名供模型框选择。查询结果会缓存一天，因此查询很快，目录不可达时也能用（显示上次保存的副本）。

### 3.3 国内常见厂商对照表

| 厂商 | 在 RayRAG 里选 | Base-Url（一般自动填好） | 备注 |
|---|---|---|---|
| 深度求索 DeepSeek | `DeepSeek` | `https://api.deepseek.com/v1` | `deepseek-flash`（V4.1）内置联网搜索、读链接与安全校验；兼容 `deepseek-chat`/`deepseek-reasoner`。原生 Anthropic Messages API 用 `https://api.deepseek.com/anthropic`（模型 `deepseek-flash` 或 `deepseek-v4-pro`）；OpenAI Responses API 用完整端点 `https://api.deepseek.com/responses` |
| 阿里通义千问 | `Tongyi-Qianwen` | DashScope 兼容地址 | chat + embedding 都有 |
| 硅基流动 | `SILICONFLOW` | `https://api.siliconflow.cn/v1` | 一家搞定 chat/embedding/rerank |
| 智谱 AI | `ZHIPU-AI` | `https://open.bigmodel.cn/api/paas/v4` | 有免费额度 |
| 月之暗面 Kimi | `Moonshot` | `https://api.moonshot.cn/v1` | 长文档友好 |
| 火山方舟（豆包） | `VolcEngine` | 方舟控制台给的地址 | 需先创建推理接入点 |
| 百度千帆 | `BaiduYiyan` | 千帆控制台给的地址 | — |
| 讯飞星火 | `XunFei Spark` | — | — |
| 腾讯混元 | `Tencent Hunyuan` | — | — |
| 任何"OpenAI 兼容"服务 | `OpenAI-API-Compatible` | 你的服务地址 | 中转站、自建网关都用这个 |

### 3.4 本机显卡跑模型（免费、数据不出门）

| 你用的工具 | 在 RayRAG 里选 | 默认地址 |
|---|---|---|
| Ollama | `Ollama` | `http://127.0.0.1:11434` |
| vLLM | `VLLM` | `http://127.0.0.1:8000/v1` |
| LM Studio | `LM-Studio` | `http://127.0.0.1:1234/v1` |
| llama.cpp (llama-server) | `OpenAI-API-Compatible` | `http://127.0.0.1:8080/v1` |
| Xinference | `Xinference` | `http://127.0.0.1:9997` |
| GPUStack | `GPUStack` | 见 GPUStack 面板 |

> Docker 里访问宿主机上的模型服务，地址要写 `http://host.docker.internal:11434`
> （Linux 上写宿主机内网 IP，例如 `http://192.168.1.10:11434`）。

本机/局域网 OpenAI-API-Compatible 端点（回环、私网 IP、单标签主机名、`.local`/`.lan`/`.home`/`.internal`）
**不设连接超时或总请求超时**，本地 GPU 模型再慢也会等它完成；公网提供商使用 10 秒连接超时和 `RAYRAG_MODEL_TIMEOUT` 预算（默认 300 秒）。

### 3.5 用环境变量接（适合批量部署）

编辑 `.env`，填这几行，然后 `docker compose up -d`：

```ini
LLM_API_BASE=http://192.168.1.10:8000/v1     # 大语言模型地址
LLM_API_KEY=sk-xxxx
LLM_MODEL=Qwen3.5-9B-Q4_K_M.gguf

EMBED_API_BASE=http://192.168.1.10:8001/v1   # 向量模型地址
EMBED_API_KEY=
EMBED_MODEL=Qwen3-Embedding-4B-Q4_K_M.gguf

RERANK_API_BASE=http://192.168.1.10:8002/v1  # 重排模型（可选）
RERANK_MODEL=bge-reranker-v2-m3
```

> 划重点：**本地模型服务如果和 RayRAG 不在同一台机器，"127.0.0.1" 一定不通**，
> 要写实际 IP。装完可以在 `System` 页面看各链路是否连通。

### 3.6 用 OpenAI 兼容客户端接入

RayRAG 提供 OpenAI 兼容接口，现成的客户端和工具可以直接指向它：

1. 头像 → **`API`** → **`Generate`** 生成 API Key。
2. 客户端 Base URL 填 `http://你的主机IP:9380/v1`，API Key 作为 Bearer Token。
3. 可用接口：
   - `POST /v1/chat/completions` —— SSE 流式（`stream: true`、`stream_options.include_usage`）、
     `tools`/`tool_choice`（按名称指定 `tool_choice` 时必须出现在 `tools` 中）、assistant `tool_calls` 与 `role=tool` 消息、字符串或 content parts
     数组；`model` 可填 `/v1/models` 返回的 `model@instance@provider` 选择器（也支持省略实例的
     `model@provider`），虚拟 id
     `rayrag-v1` 或字面量 `model` 使用租户默认对话模型。纯环境变量部署且未配置租户对话模型时，
     任意名称都会回退到 `LLM_*` 环境模型。
   - `POST /v1/embeddings` —— 字符串或数组 `input`，`encoding_format` 为 `float`（默认）或
     `base64`；省略 `model` 时使用默认向量模型。
   - `POST /v1/rerank` —— `query`、`documents` 与可选 `top_n`，返回 `index`、
     `relevance_score`，提供商上报时附带 `usage`。
   - `GET /v1/models` —— 租户对话模型选择器（空模型列表的实例会展开工厂模型）以及虚拟
     `rayrag-v1`。
4. 错误沿用 OpenAI `{ "error": { "message", "type", "param", "code" } }` 结构与对应 HTTP
   状态码。

```bash
curl http://<你的主机>:9380/v1/chat/completions \
  -H "Authorization: Bearer <api-key>" -H "Content-Type: application/json" \
  -d '{"model":"rayrag-v1","messages":[{"role":"user","content":"总结这份手册"}]}'
```

兼容 OpenAI SDK、LangChain、OpenWebUI、Dify。

`POST /api/v1/chat/completions` 是另一种 RAG 指南形状的接口（三种模式、`{code,message,data}` 包装），
OpenAI 客户端请使用未带 `/api` 前缀的 `/v1/...` 路径。

---

## 4. 常见问题（遇到问题先看这里）

**Q1：`install.sh` 报 `docker: command not found` 或 `docker compose` 不识别？**
先装 Docker（见第 1 节第一步）。Linux 上还要确认当前用户在 docker 组里：
`sudo usermod -aG docker $USER`，然后**退出重新登录**。

**Q2：9380 端口被占用，起不来？**
换端口：`./install.sh --port 8080`。已经装过的，改 `.env` 里的 `RAYRAG_PORT` 再
`docker compose up -d`。

**Q3：管理员密码有要求吗？**
注册和修改密码时至少输入 **12 位**。系统不预置任何管理员账户：
首次在浏览器注册的账户自动成为管理员。

**Q4：忘记登录密码 / 密码写错了？**
在登录页选择「忘记密码」，按验证码流程（图片验证码 → 验证码 → 新密码）重置。接口会提示验证码的送达位置；
配置 SMTP（`EMAIL_SMTP_HOST`/`EMAIL_SMTP_SERVER`、`EMAIL_SENDER`、`EMAIL_SMTP_USERNAME`、
`EMAIL_SMTP_PASSWORD`）时会通过邮件发送；否则验证码只保存在 static 目录旁的私有
`password_reset.json`（权限 0600），不会写入服务日志。
已登录时可到 头像 → `Profile` → `Password` 修改，管理员也可以在用户管理中重置其他账号密码。

**Q4b：怎么修改数据库账号密码？**
首次启动前，在 `.env` 中设置 `RAYRAG_POSTGRES_USER` 和 `RAYRAG_POSTGRES_PASSWORD`。
部署完成后，通过个人资料页修改 RayRAG 管理员密码，系统会同步数据库角色密码并保存连接配置。
PostgreSQL 角色名保持配置值。同步失败时，界面会显示修复提示。

**Q5：构建/拉镜像太慢，或者卡在下载？**
默认已经走国内镜像（DaoCloud + 清华 apt 源 + 国内 crates 源）。
如果仍然慢，可以显式指定国内档位后重试：
```bash
RAYRAG_MIRROR_PROFILE=cn docker compose build rayrag
```

**Q6：问答说"没有找到相关内容"？**
按顺序检查：① 文档状态是不是 `DONE`（`Files` 页签看）；
② `Set default models` 里 embedding 模型有没有选；③ `System` 页看 embedding 链路是否连通。

**Q7：上传的文档去哪了？我的数据存在哪？**
全部在 Docker 卷里：`rayrag-state`（文件与业务数据）、`rayrag-zvec-data`（向量索引）、
`rayrag-postgres-data`（数据库）。不会上传到任何第三方服务器。

**Q8：能处理图片、扫描件 PDF 吗？**
新建知识库默认使用内置 Rust Docling 转换器（docling.rs 2.117.3）作为版面解析器（`layout_recognize=Docling`）。默认
构建处理文本层 PDF 以及 Office/HTML/Markdown/邮件文档不需要 Python、ONNX Runtime 或模型下载；
扫描件/纯图片 PDF 会返回明确错误。启用可选 `docling-ml` Cargo 特性（`--features postgres-backend,zvec-backend,docling-ml`）可打开 Docling 完整版面/TableFormer/OCR 流水线，
该构建在编译期下载 ONNX Runtime，运行期需要 Docling ONNX 模型（默认镜像和 FPK 包不随附，
约 311 MB int8 或 468 MB 全精度，可用 内部辅助脚本 按 SHA-256 清单下载校验，放在 `.models/` 或由 `DOCLING_RS_MODELS_DIR` 指定；可选 CodeFormulaV2 另约 778 MB int8 / 1.3 GB fp32）；缺少 layout 模型时会
warning 并回退到 text-layer-only PDF 路径。标准安装如需完整 ML 解析，也可将
`DOCLING_SERVER_URL` 指向 docling-serve 实例。扫描 PDF 和图片还需要配置 OCR / 视觉模型
（`OCR` 页签或默认 `VLM` 模型）。国内可选 PaddleOCR、MinerU、SoMark、OpenDataLoader、
远程 Docling 和 OXR，也可以接本机的视觉大模型。知识库不限制文件数量；上传受
`MAX_CONTENT_LENGTH`（默认 1 GiB，`RAYRAG_MAX_UPLOAD_BYTES=0` 可取消单文件/请求上限）约束。

**Q9：为什么我的 reranker 用不了？**
本机显卡被大语言模型占满时，reranker 会加载失败。要么把 reranker 放到另一台机器/另一个端口，
要么在 `Set default models` 里**不选** rerank 模型（检索照常工作，只是不做重排）。

**Q10：怎么确认服务真的好了？**
```bash
docker compose ps                      # 两个服务都应显示 healthy
curl http://127.0.0.1:9380/api/v1/system/healthz
# {"code":0,"data":{"status":"healthy","postgres":"healthy","zvec":"healthy",...}}
```

**Q11：能不能不用 Docker？**
可以，见下一节。

**Q12：支持 Windows / macOS 吗？**
Docker 部署两个系统都能跑（Apple Silicon / arm64 也支持）。纯二进制模式目前只提供 Linux。

---

## 4b. 知识编译 / 导航树生成没有结果

如果 "Build navigation tree" 或知识编译的 **Generate** 按钮返回 `extracts: 0` / `failed: n`
而不是页面，通常问题在**对话模型端点**而不是知识库本身。按顺序检查：

1. **端点是否在运行？** 在宿主机执行：
   `curl -s -o /dev/null -w '%{http_code}\n' "$LLM_API_BASE/models"` —— 返回 `000` 表示没有服务监听。
   RayRAG 会在日志中记录原因（`wiki_gen_json: the chat call failed error=error sending request for url (…)`），
   并把本次运行标为失败。
2. **容器内能访问吗？** 运行 RayRAG 的机器上的服务在容器里**不是** `127.0.0.1`；请用 Docker
   网关地址（`docker compose exec rayrag ip route` 可查看）。向量端点返回 `200` 说明链路可用；
   若它可用而对话端点不可用，说明对话服务未启动或地址填错。
3. **不要把 `LLM_API_BASE` 指向向量端口。** 向量服务对 `/v1/chat/completions` 也会返回 HTTP 200
   和无意义文本（`systemsystemsystem…`），看起来像“模型没有抽取到实体”，实际是模型选错。
   `EMBED_API_BASE` 用于向量，`LLM_API_BASE` 用于对话。

修正后重新运行知识编译；`extracts > 0` 说明模型确实生效。

---

## 5. 日常维护：升级 / 备份 / 卸载

```bash
# 升级到最新代码
git pull
./install.sh                     # 重新构建并启动

# 看日志（排错必备）
docker compose logs -f rayrag

# 停止 / 启动
docker compose stop
docker compose start

# 备份（把数据卷打包到当前目录）
docker run --rm -v rayrag-state:/data -v "$PWD":/backup alpine \
  tar czf /backup/rayrag-backup-$(date +%F).tar.gz -C /data .

# 卸载（保留数据）
docker compose down

# 卸载并删除全部数据（不可恢复！）
docker compose down -v
```

### 版本说明

RayRAG 以 `0.x.y` 小版本发布；同一 `0.x` 系列内升级会保留现有数据卷与配置。`1.0.0` 保留给维护者明确批准之后。

---

## 6. 不用 Docker：纯 Linux 安装

需要三样：**Rust 1.101+**、一个 **PostgreSQL 18.7**、**zvec 动态库**。
扫描 PDF 页面渲染与图片裁剪还需要 Ghostscript（`gs`）。

```bash
# 1) 装 Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# 2) 编译（PostgreSQL 元数据 + zvec 原生向量后端，两者都是默认 feature）
#    ZVEC_LIB_DIR 指向含 libzvec_c_api.so 与 TARGET 的目录
export ZVEC_LIB_DIR="$HOME/.local/lib/zvec/0.9.0"   # 与锁定的 zvec-rust v0.9.0 一致
cargo build --release --locked

# 3) 配置
export RAYRAG_POSTGRES_URL='postgresql://数据库角色:数据库密码@127.0.0.1:5432/rayrag'
# 启动后在网页中注册首个管理员账号。

# 4) 启动
./target/release/rayrag serve --port 9380
```

`postgres-backend` 与 `zvec-backend` 都是默认 feature，所以上面的命令就是发行配置，二进制**默认用 zvec**：
用 `RAYRAG_ZVEC_DIR=/var/lib/rayrag/zvec` 指定向量数据目录（默认 `./zvec-data`）。构建时解析到的
`ZVEC_LIB_DIR` 会写进二进制的 runpath，运行时不需要再设 `LD_LIBRARY_PATH`。若环境里没有原生库，可用
`cargo build --release --locked --no-default-features --features postgres-backend` 退回可移植的 JSON 索引
（并把 `RAYRAG_VECTOR_BACKEND=json`）。

> 完整环境变量参考、部署与私有化注意事项见 [`docs/advanced.md`](docs/advanced.md)。

---

## 7. 飞牛 fnOS 应用（FPK）

在飞牛 fnOS NAS 上，可以直接从应用中心安装 RayRAG，不用自己装 Docker。安装包里自带
Rust 服务、PostgreSQL 18.7、zvec 和全部运行库，安装后桌面会出现 RayRAG 图标。

1. 到 [Releases](https://github.com/Junesgone/RayRAG/releases) 下载 `rayrag_<版本>_x86_64.fpk`（x86 设备）
   或 `rayrag_<版本>_aarch64.fpk`（ARM 设备）；
2. 打开飞牛「应用中心 → 手动安装」，选择该 `.fpk` 并确认；
3. 按安装向导确认（内置 PostgreSQL 密码默认 `admin`），然后打开应用图标并**注册第一个账号**
   （自动成为管理员）；
4. 应用默认监听 **9395** 端口（不是 9380）；若该端口被占用会自动顺延到下一个空闲端口，
   并把 `RAYRAG_PORT` 记录在应用运行目录的 `rayrag.env`（通常为 `/var/apps/rayrag/var/rayrag.env`）。

数据库和用户数据保存在安装时选择的存储空间里的 `rayrag` 共享目录中，备份时直接复制该目录即可。
FPK 安装同样需要 `PATH` 中有 `ffmpeg` 与 Ghostscript（`gs`），用于视频描述与本地 PDF 页面渲染
（`gs` 不在 `PATH` 时设置 `RAYRAG_GS_BIN`）。需要自行打包时执行 `./fpk/build-fpk.sh`
（详见 [`fpk/README.md`](fpk/README.md)）：x86_64 安装包包含基线 zvec 库与无 zvec 后备二进制，
aarch64 安装包使用 `RAYRAG_FPK_ARCH=aarch64` 构建；便携版 PostgreSQL 默认从阿里云 Maven 镜像下载，
国内网络可直接使用。

**CPU 兼容性**：x86_64 安装包与 Docker 镜像内置按 x86-64-v2（SSE4.2/POPCNT）
基线编译、保留运行时 AVX2/AVX-512 分发的 zvec 库，因此在没有 AVX2 的 CPU
（例如 Intel Celeron N5105/N5095/N6005）上也能直接使用 zvec 向量检索。
安装包同时保留不含 zvec 的 `rayrag-json` 后备二进制：当无 AVX2 的机器使用
未内置基线库的旧包时会自动切换，也可通过 `RAYRAG_FPK_FORCE_JSON=1` 或
`RAYRAG_FORCE_JSON=1` 强制使用便携 JSON 向量索引（用于排查 zvec 兼容性问题）。

---

## 8. 这个项目有什么

| 页面 | 能干什么 |
|---|---|
| `Knowledge Base` | 建知识库、上传/解析文档、切片查看与编辑、知识图谱、检索测试、日志 |
| `Chat` | 建对话助手、流式回答、引用溯源、会话管理 |
| `Search` | 多知识库联合检索、重排、相关搜索推荐 |
| `Agent` | 可视化画布编排：检索、联网搜索、代码执行、条件分支、循环；每个智能体都有运行日志，可检索、排序、导出 CSV |
| `Files` | 统一管理所有已上传文件 |
| `Skills` | 技能检索配置、技能索引 |
| `Memories` | 长期记忆（对话记忆写入与召回） |
| `Model providers` | 73 家提供商目录、71 张可添加卡片（含本机运行时与 OCR 服务）的接入与默认模型设置 |
| `Data sources` | 从 S3、Notion、语雀、飞书、GitLab、WebDAV 等 40 种来源同步文档 |
| `Chat channels` | 管理内置聊天适配器（Telegram、Discord、飞书、钉钉、企业微信、QQ、LINE、WhatsApp 与通用 Webhook）的机器人凭据，并绑定 Agent 画布自动回复 |
| `System` / `Admin` | 运行状态、用户与团队、权限、监控 |
| `API` | OpenAI 兼容接口：`/v1/chat/completions`、`/v1/embeddings`、`/v1/rerank`、`/v1/models`，可直接接 LangChain、OpenWebUI、Dify |

**技术栈**：Rust（Axum + Tokio）· zvec 向量库 · PostgreSQL 18.7 · 单二进制部署。

**与 RAGFlow 的关系**：界面层级、按钮、交互对齐 RAGFlow v0.27.2；
解析管线用 Rust 重写；把 MySQL / Elasticsearch / Redis / MinIO 换成了
PostgreSQL + zvec，部署更轻。

---

### 文档格式与解析配置

- **默认版面解析器：** 新建知识库默认使用内置 Rust Docling 转换器（docling.rs 2.117.3，`layout_recognize=Docling`）。默认构建处理 DOCX、XLSX、PPTX、HTML、Markdown、邮件与带文本层 PDF，无需 Python、PyTorch、ONNX Runtime 或模型下载；扫描件/纯图片 PDF 会返回明确错误而不是空正文。启用可选 Cargo 特性 `docling-ml`（`cargo build --release --locked --features postgres-backend,zvec-backend,docling-ml`）可打开 Docling 完整版面/TableFormer/OCR 流水线；该构建在编译期下载 ONNX Runtime（`cdn.pyke.io`），运行期需要 Docling ONNX 模型（int8 layout + fp16 TableFormer/OCR 约 311 MB，全精度约 468 MB；仓库、默认镜像与 FPK 包均不随附），模型按工作目录 `.models/` → `DOCLING_RS_MODELS_DIR` → 可执行文件目录解析；可运行 内部辅助脚本 按固定 SHA-256 清单下载并校验（支持按 stage 选择、`--mirror cn`、缓存、`--dry-run`、`--verify-only`、`--offline`；可选 CodeFormulaV2 约 778 MB int8 或约 1.3 GB fp32；参数与离线/Docker/FPK 用法见 `scripts/docling-models.md`）；缺少 layout 模型时会 warning 并回退到 text-layer-only PDF 路径，缺少 TableFormer/OCR 阶段仅降级对应阶段。可用 `DOCLING_LAYOUT_ONNX`、`DOCLING_TABLEFORMER_ENCODER/DECODER/BBOX`、`DOCLING_OCR_DET_ONNX/REC_ONNX/DICT/TEXTLINE_ORI_ONNX` 与 `DOCLING_CODE_FORMULA_DIR` 单独覆盖模型文件/目录。标准安装如需完整 ML 解析，可将 `DOCLING_SERVER_URL` 指向 docling-serve 实例；Docker 可用 `--build-arg RAYRAG_DOCLING_ML=1` 构建（也可把 `docling-ml` 加入 `RAYRAG_FEATURES`；构建需访问 `cdn.pyke.io`，除非预置 ONNX Runtime 缓存），并把模型挂载到 `/app/.models` 或让 `DOCLING_RS_MODELS_DIR` 指向挂载目录；FPK 设置 `RAYRAG_FPK_DOCLING_ML=1`（可选 `RAYRAG_FPK_DOCLING_MODELS=/path/to/.models` 打包已校验的模型目录）。
- **解析方法（chunk method）：** 知识库解析配置提供 General（naive）、Book、Email、Laws、Manual、One、Paper、Picture、Presentation、Q&A、Table、Tag、Resume（API 还接受 `knowledge_graph` 与 `audio`）。结构化方法会把已提取文本整理为章节、问答对、表格行、标签对或简历字段；Resume 使用确定性的中英文正则提取，并按基本信息、教育、技能、工作经历等字段组切块，管线另提供可选 LLM 抽取路径（失败回退正则并记录 warning；当前生产解析流程尚未自动注入模型）；未知方法回退 General（naive）切块器。
- **PDF 文本层与本地 OCR：** 内置 PDF 解析器提取文本层、大纲、嵌套 Form 文本与 CMap/CID 字体映射。仅含图像或图文混排（混合页）的页面由 Ghostscript 在本地渲染（216 DPI）后交给已配置的 OCR 客户端（`RAYRAG_OCR_PROVIDER`，如 PaddleOCR、DeepSeek OCR 或 OCR 代理）；OCR 前会从渲染图中裁掉文本层字形，再与文本层合并。未配置 OCR 客户端时页面会报告页码和配置步骤；也可以在知识库解析配置中选择 PDF 版面后端（`PaddleOCR`、`MinerU`、`Mistral OCR`、`SoMark`、`OpenDataLoader`、`MonkeyOCRv2`、`Docling` 或 `OXR`）并配置地址与凭据。
- **内置 PDF 版面（无需版面模型）：** 未选择外部版面后端时，内置 PDF 路径会按坐标从文本层推断表格（对齐的多单元格行）与图片（带 `Figure N`/`Fig. N`/`图 N` 题注或足够大的图像区域），输出带位置标签的类型化 section；检测不到结构时保留原有的定位文本输出。本地页面渲染分批进行（每批 8 页），单次渲染默认上限 1000 页，单份文档累计 PNG 预算默认 512 MiB（`RAYRAG_PDF_RENDER_BUDGET_BYTES` 可调），并在阻塞线程池执行，避免大扫描件占满内存。
- **标签集：** 使用 `Tag` 解析方法的知识库是“描述–标签”对组成的标签集（XLSX/CSV/TXT）。其它知识库通过 `parser_config.tag_kb_ids` 引用它；解析会为 chunk 写入 `tag_feas`，聊天/检索用同一标签集给查询打标签并提升匹配 chunk 的排序（`topn_tags`，聊天默认 3）。可用 `RAYRAG_CHAT_TAG_KB_IDS` / `RAYRAG_CHAT_TOPN_TAGS` 设置聊天默认值，在知识库 Tags 视图或 `GET/DELETE/PUT /api/v1/datasets/{id}/tags` 管理标签。
- **Ghostscript：** 本地 PDF 页面渲染（扫描页 OCR、图片/表格裁剪）需要 Ghostscript（`gs`）。Docker 镜像已内置；纯 Linux 或 FPK 安装需将其放入 `PATH`（例如 `apt-get install ghostscript`），或用 `RAYRAG_GS_BIN` 指向 `gs` 可执行文件。`RAYRAG_GS_CMAP_DIR` 覆盖 CMap 资源目录（默认自动探测 Ghostscript 安装目录的 `Resource/CMap`）。
- **图片：** JPG/JPEG/PNG/WebP/GIF/BMP/TIFF 需要可用的 OCR 客户端，或租户默认“图像转文本”模型支持图片输入且已配置 API 地址与凭据。BMP/TIFF 在限制解码的前提下转为 PNG 发送；有效小图不会按文件大小跳过。缺少配置、请求失败或返回空内容会提示明确错误，不再把图片元数据占位符当正文。独立 `picture` 解析入口同样提取图片文字，缺少识别配置时返回配置指引。
- **SVG：** 仅提取文字元素；仅含路径或已转曲文字的图片请导出 PNG/JPEG 后配置 OCR 或图像转文本模型；仅有图片标记而没有正文的 SVG 不会解析成功。
- **OCR 与 PDF 版面后端：** `RAYRAG_OCR_PROVIDER=proxy` + `RAYRAG_OCR_BASE_URL`；`paddleocr` + `PADDLEOCR_BASE_URL`/`PADDLEOCR_ACCESS_TOKEN`/`PADDLEOCR_ALGORITHM`；`deepseek` + `RAYRAG_OCR_BASE_URL`/`RAYRAG_OCR_API_KEY`；`opendataloader` + `OPENDATALOADER_*`；或 PDF 版面后端。OXR 需要 `OXR_BASE_URL`（要求认证时另配 `OXR_API_KEY`）。SoMark 使用 `SOMARK_BASE_URL`/`SOMARK_API_KEY`；Mistral OCR 使用 `MISTRAL_OCR_API_KEY`/`MISTRAL_OCR_BASE_URL`/`MISTRAL_OCR_MODEL`；MinerU 使用 `MINERU_APISERVER`、`MINERU_API_KEY`（如需要）、`MINERU_BACKEND`（`pipeline`、`vlm-engine`、`hybrid-engine`、`vlm-http-client`、`hybrid-http-client`；也兼容既有后端名称）以及用于两个 HTTP 模型后端的 `MINERU_SERVER_URL`。修改服务端环境后请重启并重新解析；外部 PDF 解析失败会附带提供商名称与配置检查。
- **视觉模型超时：** 本地/局域网视觉端点不设连接超时或总请求超时；公网端点使用 10 秒连接超时与 `RAYRAG_MODEL_TIMEOUT`，响应体大小限制仍然生效。
- **PDF 细节：** 绘制了图像/Form 内容却未提取到文字的页面会报告页码；嵌套 PDF Form 按局部字体与坐标提取，损坏或循环引用会报告页码与资源名；单引号/双引号文本操作保留换行、字符间距与单词间距；页面或字体映射流无法解码时报告页码、字体名与修复建议。
- **Office、CSV 与文本：** 旧版 DOC 请先转换为 DOCX；旧版 XLS 通过 calamine 原生读取；CSV/XLS/XLSX 包含 1000 行之后的数据和全部工作表、可读日期时间与 True/False 布尔值，CSV 读取失败会提示修复并另存为 UTF-8。损坏或加密的 Office/PDF 会报告文件名、底层错误与修复步骤。YAML/YML、TOML 和 EML 作为文本类文档进入完整解析与检索管道；Office 格式为 DOCX/XLSX/XLS/PPTX。CLI `parse` 使用环境客户端，不加载网页租户的视觉模型。
- **音频：** 需要 `RAYRAG_ASR_API_BASE` 与 `RAYRAG_ASR_MODEL`，需要鉴权时填写 `RAYRAG_ASR_API_KEY`；服务须支持 `/audio/transcriptions`。缺少客户端、请求失败或转写为空会给出配置建议，不把音频元数据当正文入库。
- **视频：** `.mp4`、`.mov`、`.avi`、`.flv`、`.mpeg`、`.mpg`、`.webm`、`.wmv`、`.3gp`、`.3gpp`、`.mkv` 由默认视觉模型描述：用 `ffmpeg`/`ffprobe` 抽取时长 10% / 50% / 90% 处的三帧并合并为一次请求。可用 `parser_config.video_prompt` 自定义提示词；Docker 镜像已内置 `ffmpeg`，纯主机或 FPK 需在 `PATH` 中安装（缺失时会给出安装指引）。

### 数据源：WebDAV 与本地目录

在数据源页面添加 **Data source**；WebDAV 与本地目录数据源会递归遍历配置目标下的所有子目录，并保留文件原始字节。
重复同步是幂等的：名称和内容哈希都未变化的文件会计入 `unchanged`，不会重复生成文档。
单次同步批次受 `RAYRAG_CONNECTOR_BATCH_LIMIT_BYTES` 限制（默认取当前可用内存的 1/4），数据源的 timeout 设置约束整次连接器运行。

WebDAV 通过 HTTPS 连接本地局域网主机（私网 IP、单标签主机名或 `.local`/`.lan`/`.home`/`.internal`
后缀）时，会自动接受 NAS 常见的自签名证书；公网主机仍进行完整证书校验。设置
`RAYRAG_WEBDAV_ALLOW_INSECURE_TLS=1` 可对其他主机也允许自签名证书。

### 聊天渠道

设置侧边栏的 **聊天渠道** 页面（`/user-setting/chat-channel`）用于保存内置适配器的机器人凭据：
Telegram、Discord、飞书、钉钉、企业微信、QQ、LINE、WhatsApp 与通用 Webhook。启用的机器人会随
服务启动（来自页面记录，或 `RAYRAG_CHANNELS_CONFIG` / 各平台环境变量），平台回调在
`/api/v1/channels/...` 下接收（适配器按平台支持的能力做校验/解密）。每个机器人可绑定一个
**Agent** 画布（`agent_id`，或用 `chat_id` 指向已存在的 Agent）；入站消息会执行该 Agent 并把答案发回同一个会话。未显式绑定且已配置模型时回退内置 `default` Agent，否则回复明确的“尚未连接”提示；路由方式、WhatsApp 外部网关与配置细节见 [`docs/advanced.md`](docs/advanced.md)。

## 9. 更多文档

| 文档 | 内容 |
|---|---|
| [`README.md`](README.md) | 本 README 的英文版 |
| [`docs/advanced.md`](docs/advanced.md) | 架构、关键环境变量与默认值、密码与 TLS、Agent 画布执行器、各解析器接入 |
| [`docs/providers-cn.md`](docs/providers-cn.md) | 国内网络环境下的模型端点、连接器与搜索源选择 |
| [`.env.example`](.env.example) | 带注释与默认值的完整配置模板 |
| [`CHANGELOG.md`](CHANGELOG.md) | 版本更新历史 |
| [`NOTICE`](NOTICE) | 对标来源与第三方资产说明 |

---

## 许可证

Apache License 2.0，见 [`LICENSE`](LICENSE)。
