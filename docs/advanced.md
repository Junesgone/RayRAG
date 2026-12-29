# RayRAG 高级文档

面向部署、集成与二次开发的技术参考：架构、解析器接入、Agent Canvas、Memory、环境变量与部署形态。

## 项目状态

- 版本：**v0.130.145**（见 `Cargo.toml` 与 `CHANGELOG.md`）；默认 Rust 工具链 **1.101.0**；嵌入式 Docling **2.117.3**（完整 ML 流水线 `docling-ml` 为可选特性）。
- 运行形态：纯 Linux（直接运行二进制）、Docker Compose 与 fnOS FPK 均为一等支持；向量后端 zvec **0.9.0**，元数据镜像到 **PostgreSQL 18.7**（本地 JSON 为运行真源），不使用 MySQL。
- 许可：Apache License 2.0，见 `LICENSE`；对标来源与第三方资产说明见 `NOTICE`。

## 架构

```
Document (.pdf/.docx/.xlsx/.pptx/.html/.md/.csv/.txt/图片/音视频)
    │
    ▼
┌──────────────────────────────────────────────┐
│ parser/  文档解析（默认内置 Docling）          │
│  ├── docling.rs   嵌入式 Docling 文档模型      │
│  ├── pdf.rs       PDF 文本层 / 混合页 OCR      │
│  ├── docx.rs      Word 解析                   │
│  ├── xlsx.rs      Excel/CSV 解析              │
│  ├── html.rs / markdown.rs / txt.rs           │
│  └── figure.rs / video.rs / audio (ASR)       │
└──────────────────────────────────────────────┘
    │ Document { content, metadata }
    ▼
┌──────────────────────────────────────────────┐
│ chunk/   分块                                  │
│  ├── tokenizer.rs  Unicode 感知的令牌计数       │
│  └── naive.rs      令牌分块 + 重叠 / 模板        │
└──────────────────────────────────────────────┘
    │ Vec<Chunk> { content, tokens }
    ▼
┌──────────────────────────────────────────────┐
│ embed/   向量化（OpenAI 兼容 / 本地 Candle）    │
└──────────────────────────────────────────────┘
    │ Chunk { embedding }
    ▼
┌──────────────────────────────────────────────┐
│ store/   存储（zvec 0.9.0 替代 ES）            │
│  └── JSON 索引为真源 + PostgreSQL 快照镜像      │
└──────────────────────────────────────────────┘
```

**与 RAGFlow 的关系**：页面层级、按钮与交互对标 RAGFlow v0.27.2；解析管线用 Rust 重写；MySQL / Elasticsearch / Redis / MinIO 由 PostgreSQL + zvec 替代。Agent Canvas 的 DSL、组件名与 HTTP 形状保持兼容；个别高级能力见对应章节的说明。

## 解析器与文档格式

### 默认解析器与格式支持

- **Docling（默认版面解析器）**：新建知识库默认 `layout_recognize=Docling`。默认构建（仅 `pdf-text`）的嵌入式 Rust Docling 转换器（docling.rs 2.117.3）直接输出 Docling 文档模型与 Markdown，支持带文本层的 PDF 以及 DOCX、XLSX、PPTX、HTML、Markdown、email 等，无需 Python、PyTorch、ONNX Runtime 或模型下载；扫描件/纯图片 PDF 会返回明确错误。CSV 由独立解析器处理。
- **可选 `docling-ml` 特性**：需要完整 layout/TableFormer/OCR 时显式启用 `docling-ml`（默认镜像与 FPK 包不启用，也不随附 ONNX Runtime 与模型）；模型查找顺序、单文件覆盖、无模型回退与 Docker 用法见下文 Docling 章节。需要完整 ML 解析但不想本地装模型时，可改用 `DOCLING_SERVER_URL` 指向远程 `docling-serve`。
- **结构化解析方法（`chunk_method`）**：知识库 Configuration 可选择 General（naive）、Book、Email、Laws、Manual、One、Paper、Picture、Presentation、Q&A、Table、Tag、Resume（API 另接受 `knowledge_graph`、`audio`）；未知方法回退 General（naive）。Book/Paper/Laws/Manual 按标题层级、Email 按 RFC822/MIME、Presentation 按页、Q&A 按问答对、Table 按表头/行、Tag 按描述–标签对、Resume 按字段整理已提取文本；PDF/Office 仍先走版面/OCR 提取。Resume 默认使用内置中英文正则提取（管线另提供四个子任务的可选 LLM 抽取接口，失败时回退正则并记录 warning；当前生产解析流程尚未自动注入对话模型）；后处理包含来源文本校验、日期/电话/性别归一化、公司/日期重叠去重与必需字段补全，最终按基本信息、教育、技能与证书、工作概览及逐段经历切块。
- **Office / CSV / 文本**：DOCX、XLSX、XLS（calamine 原生读取）、PPTX、HTML、Markdown、TXT、CSV、YAML/YML、TOML、EML；旧版 DOC 需先转换为 DOCX。CSV/XLS/XLSX 包含 1000 行之后的数据、全部工作表、可读日期时间和 True/False 布尔值。
- **图片**：JPG/JPEG/PNG/WebP/GIF/BMP/TIFF；BMP/TIFF 在受限解码后转为 PNG 供视觉请求使用。OCR 客户端或租户默认图像转文本模型（`VLM`）至少配置一个；短 OCR 文本（32 单位门限）会用视觉模型补全。
- **SVG**：仅提取文本元素；路径或转曲文字需导出为 PNG/JPEG 后走 OCR/视觉识别。
- **音频**：OpenAI 兼容 `/audio/transcriptions`，需要 `RAYRAG_ASR_API_BASE`、`RAYRAG_ASR_MODEL`，鉴权时配 `RAYRAG_ASR_API_KEY`。
- **视频**：`.mp4/.mov/.avi/.flv/.mpeg/.mpg/.webm/.wmv/.3gp/.3gpp/.mkv`，用 `ffmpeg`/`ffprobe` 抽取时长 10%/50%/90% 处三帧，由默认视觉模型合并为一段描述；`parser_config.video_prompt` 可定制提示词。
- **错误与修复指引**：损坏、加密、空文件、旧格式或 provider 配置缺失都会返回文件名、页码/字体名/资源名及修复步骤，而不是静默产出空正文。

### PDF 与 Ghostscript 本地渲染

内置 PDF 解析器读取文本层、大纲/书签、CMap/CID 字体映射、嵌套 Form 文本与坐标，并保留单/双引号文本操作符的换行与字符/单词间距。对仅含图像或图文混排（混合页）的页面：

- 使用 Ghostscript 在本地把页面渲染为 216 DPI PNG；文本层字形会在 OCR 前从渲染图中裁掉（避免重复），OCR 文本与文本层合并。
- OCR 客户端由 `RAYRAG_OCR_PROVIDER` 选择（`proxy` / `paddleocr` / `deepseek` / `opendataloader` / `legacy`），需通过客户端健康检查。未配置 OCR 客户端或 Ghostscript 时，页面会报告页码并给出安装/配置步骤。
- 对于 PDF 版面、表格与扫描页解析，也可在知识库解析配置中选择 `layout_recognize`（如 `PaddleOCR`、`MinerU`、`Mistral OCR`、`SoMark`、`OpenDataLoader`、`MonkeyOCRv2`、`Docling`、`OXR`）并配置对应 provider。
- **默认内置版面（未选用外部版面后端时）**：按文本层坐标推断结构——连续多单元格行且列起点对齐的表格（输出 Markdown 表格），以及带 `Figure N`/`Fig. N`/`图 N` 题注或边长/面积超过阈值的图片区域（相邻图片 XObject 会合并为同一图）；输出带类型化 section 标记（`<!--TABLE_START-->`/`<!--IMAGE_START-->`）与位置标签，供切块与媒体描述复用。检测不到结构时保留原有定位文本输出。本地页面渲染按批执行（每批最多 8 页，单次渲染默认上限 1000 页）并运行在阻塞线程池，单份文档累计 PNG 字节预算默认 512 MiB（`RAYRAG_PDF_RENDER_BUDGET_BYTES`，正整数生效；超限错误会提示提高预算、降低 DPI 或拆分 PDF）。
- **Ghostscript 配置**：默认从 `PATH` 查找 `gs`；`RAYRAG_GS_BIN` 可指定可执行文件。`RAYRAG_GS_CMAP_DIR` 覆盖 CMap 资源目录（多个路径用系统路径分隔符分隔）；未设置时自动探测 `RAYRAG_GS_BIN` 前缀、`/usr/share/ghostscript`、`/usr/local/share/ghostscript`、Homebrew 路径与 `/var/lib/ghostscript/CMap` 等。预定义 Adobe CMap 名称、CID 宽度与 `usecmap` 链会被解析，缺失资源时回退到内置映射并继续解析。
- Docker 镜像内置 `ghostscript`；纯 Linux 与 FPK 需要自行安装（例如 `apt-get install ghostscript`）。

### 图片、OCR 与视觉模型

- **OCR provider**：
  - `proxy`：`RAYRAG_OCR_PROVIDER=proxy` + `RAYRAG_OCR_BASE_URL`。
  - `paddleocr`：`PADDLEOCR_BASE_URL`（默认 `https://paddleocr.aistudio-app.com`）、`PADDLEOCR_ACCESS_TOKEN`、`PADDLEOCR_ALGORITHM`（默认 `PaddleOCR-VL`；支持 `PaddleOCR-VL`、`PaddleOCR-VL-1.6`、`PaddleOCR-VL-1.5`、`PP-OCRv5`、`PP-OCRv6`、`PP-StructureV3`）。
  - `deepseek`：`RAYRAG_OCR_BASE_URL=https://api.deepseek.com`，key 回退 `DEEPSEEK_API_KEY`；`RAYRAG_OCR_RICH_LAYOUT=1` 启用版面 figure 输出。
  - `opendataloader`：复用 OpenDataLoader 的 `/file_parse`（仅 PDF）。
  - `legacy`：旧 `paddleocr-gpu-proxy` 兼容（`RAYRAG_OCR_PROVIDER=legacy`）。
- **图片解析管线**：PaddleOCR 布局直接走 OCR；否则依次尝试 OCR 客户端与服务端视觉模型，短文本由视觉模型补充描述；均不可用时返回配置指引。独立 `picture` 入口与上传图片共用同一逻辑。
- **视觉模型**：OpenAI 兼容 `chat/completions` + `image_url` data URL；本地/局域网端点不设连接与总请求超时，公网端点使用 10 秒连接超时与 `RAYRAG_MODEL_TIMEOUT`（默认 300 秒，钳制 1..1800）。响应体大小受 `RAYRAG_HTTP_BODY_LIMIT_BYTES`（默认 32 MiB）限制。
- **服务端 `parser_config.layout_recognize`** 可设为 `PaddleOCR` 或 `<model>@<instance>@PaddleOCR`；显式 PaddleOCR 布局还使用 `PADDLEOCR_ALGORITHM`。

### OpenDataLoader

默认关闭。设置 `OPENDATALOADER_APISERVER` 后，RayRAG 先探测 `GET /health`，再向 `POST /file_parse` 提交 `application/pdf` multipart（可选 Bearer 鉴权，`OPENDATALOADER_API_KEY`，超时 `OPENDATALOADER_TIMEOUT` 默认 600 秒），并透传 `hybrid`、`image_output`、`sanitize`。响应优先转换 JSON 文档的文本、表格、图片与公式节点；无法读取时回退 `md_text`。支持 `parse_method` 类型化 section、位置标签、空表格保留以及图片/表格裁剪后的视觉描述；裁剪依赖 Ghostscript 与租户视觉模型。

```bash
export OPENDATALOADER_APISERVER=http://127.0.0.1:9383
export OPENDATALOADER_API_KEY='<optional-secret>'
export OPENDATALOADER_TIMEOUT=600

cargo run --bin rayrag -- parse document.pdf --layout-recognize OpenDataLoader
```

### Docling

默认版面解析器。知识库 `parser_config.layout_recognize` 可设为 `Docling` 或 `<model>@<instance>@Docling`。

- **默认构建（不启用 `docling-ml`）**：默认 features 仍为 `postgres-backend,zvec-backend`，嵌入式 `docling.rs` 仅启用 `pdf-text`；可解析 DOCX/XLSX/PPTX/HTML/Markdown/email 与带文本层的 PDF，不需要 Python、PyTorch、ONNX Runtime 或任何模型文件。扫描件/纯图片 PDF 在默认构建不做 OCR，会返回明确错误并提示使用 `--features docling-ml` 并安装 Docling ONNX 模型，或上传带文本层的文件。默认构建下设置 `DOCLING_FORMULA_ENRICHMENT` 会记录 warning 并跳过本地公式解码。
- **可选 `docling-ml`（完整 layout/TableFormer/OCR）**：构建命令 `cargo build --release --locked --features postgres-backend,zvec-backend,docling-ml`（`docling-ml = ["docling/pdf"]`）。该特性依赖 `ort` 的 download-binaries，构建期会从 `cdn.pyke.io` 下载 ONNX Runtime（离线构建不友好）；全量模型需另行准备：layout + TableFormer + OCR 约 311 MB（int8 layout + fp16 encoder）或 468 MB（全精度），可选 CodeFormulaV2 默认 int8 约 778 MB、fp32 约 1.3 GB。仓库、默认 Docker 镜像与 FPK 包均不携带这些模型或 ONNX Runtime。
- **模型解析顺序**：工作目录 `.models/` → `DOCLING_RS_MODELS_DIR` → 可执行文件目录及其上一级的 `.models/`。常用文件包括 `layout_heron_int8.onnx`/`layout_heron.onnx`、`tableformer/{encoder_fp16.onnx|encoder.onnx, decoder_kv_layers.onnx|decoder_kv.onnx|decoder.onnx, bbox.onnx 及 .data 伴随文件}`、`ocr_det.onnx`、`ocr_rec_v6.onnx`+`ocr_rec_v6_dict.txt`（或 `ocr_rec_en.onnx`+`en_dict.txt`、`ocr_rec.onnx`+`ppocr_keys_v1.txt`）、`ocr_textline_ori.onnx`。可按需只保留 layout/TableFormer/OCR 文件。
- **模型下载与校验脚本**：内部辅助脚本 配合固定清单 `scripts/docling-models.tsv`（每文件的 stage、路径、SHA-256 与字节数）按 stage 下载并逐字节校验；仓库、默认镜像与 FPK 不提交或自动下载模型，细节见 `scripts/docling-models.md`。常用参数：`--models-dir DIR`（默认 `$DOCLING_RS_MODELS_DIR` 或 `$PWD/.models`）、`--stage layout|tableformer|ocr|ocr-fallback|code-formula`（可重复；默认 layout、tableformer、ocr）、`--asset NAME`（只拉取指定清单资源，可重复并覆盖 `--stage`，如 `layout_heron_int8.onnx`）、`--manifest FILE`（替换固定清单文件）、`--fp32`、`--with-code-formula`、`--with-ocr-fallback`、`--with-attribution`、`--mirror auto|cn|global`（`auto` 探测 GitHub 可达性，`cn` 依次尝试 ghfast.top、xget、gh-proxy 与 GitHub；OCR 回退走 ModelScope/Hugging Face）、`--base-url URL`、`--hf-endpoint URL`、`--cache-dir DIR`、`--source-dir DIR`、`--offline`、`--dry-run`、`--list`、`--verify-only`、`--force`、`--no-fallback`；`--list`/`--dry-run`/`--verify-only` 不写文件、不访问网络。下载先按 SHA-256 校验再原子落到模型目录，缓存按内容寻址并在复用前重新校验。脚本环境覆盖：`RAYRAG_DOCLING_MIRROR`（或 `RAYRAG_MIRROR_PROFILE`）、`RAYRAG_DOCLING_MODELS_BASE` / `DOCLING_RS_MODELS_URL`、`RAYRAG_HF_ENDPOINT` / `HF_ENDPOINT`、`RAYRAG_DOCLING_CACHE_DIR`、`RAYRAG_MODELSCOPE_BASE`、`DOCLING_RS_MODELS_DIR`。
- **单文件覆盖**：`DOCLING_LAYOUT_ONNX`、`DOCLING_TABLEFORMER_ENCODER` / `DOCLING_TABLEFORMER_DECODER` / `DOCLING_TABLEFORMER_BBOX`、`DOCLING_OCR_DET_ONNX` / `DOCLING_OCR_REC_ONNX` / `DOCLING_OCR_DICT` / `DOCLING_OCR_TEXTLINE_ORI_ONNX`、`DOCLING_CODE_FORMULA_DIR` 优先于目录解析。
- **无模型回退（docling-ml 构建）**：转换前用 `docling::model_inventory()` 检测（不加载 ONNX session），并额外检查 `.models/ocr_det.onnx` / `DOCLING_OCR_DET_ONNX`（引擎清单未列出检测器阶段）。缺少 layout 模型时记录一次 warning 并自动回退到 text-layer-only PDF 路径（数字版 PDF 仍可解析；扫描件返回含 `.models/`、`DOCLING_RS_MODELS_DIR` 与 内部辅助脚本 指引的错误）；layout 存在但 TableFormer/OCR 缺失时仅降级对应阶段（warning 列出缺失阶段及其单文件覆盖变量；表格退化为几何结构、缺失 OCR 阶段跳过）；找不到 `.models/code_formula/vision*.onnx` 时记录 warning 并跳过公式增强。OCR 仅对 PDF 与图片路径生效。
- **远程引擎**：设置 `DOCLING_SERVER_URL`（默认本地端口 5001 的 `docling-serve`）后优先调用 `/v1/convert/source`（稳定版）并回退 `/v1alpha/convert/source`；`DOCLING_API_KEY` 提供可选 Bearer；`DOCLING_TIMEOUT` / `RAYRAG_DOCLING_TIMEOUT` 默认 600 秒；`DOCLING_FORMULA_ENRICHMENT` 向远程请求发送 `do_formula_enrichment: true`。
- **Docker**：默认 `RAYRAG_FEATURES=postgres-backend,zvec-backend`，镜像不启用 `docling-ml`、不内置模型。可选 `--build-arg RAYRAG_DOCLING_ML=1`（或把 `docling-ml` 加入 `RAYRAG_FEATURES`）；构建需从 `cdn.pyke.io` 下载 ONNX Runtime，除非预置 BuildKit 缓存挂载 `/opt/ort-cache`（`ORT_CACHE_DIR`）或提供本地运行时（`ORT_LIB_LOCATION` / `ORT_LIB_PATH`）。启用时 JSON 兜底二进制同样带 `docling-ml`。镜像仍不内置模型：运行时把模型挂载到 `/app/.models`（工作目录 `/app`）或用 `DOCLING_RS_MODELS_DIR` 指向挂载目录；镜像在 `/opt/rayrag/` 附带模型下载/校验脚本与清单，可执行 `docker run --rm -v /host/models:/app/.models:ro rayrag:docling-ml /opt/rayrag/fetch-docling-models.sh --verify-only --models-dir /app/.models`。远程 `docling-serve` 是不想本地安装模型时的替代。
- **FPK**：默认特性仍为 `postgres-backend,zvec-backend`；设置 `RAYRAG_FPK_DOCLING_ML=1`（或把 `docling-ml` 加入 `RAYRAG_FPK_FEATURES`）构建带 ML 的包；可选 `RAYRAG_FPK_DOCLING_MODELS=/path/to/.models` 把本地已校验模型打包到 `app/runtime/.models`（脚本从不下模型；缺少 layout 模型或未启用 `docling-ml` 会拒绝构建，模型随包放在可执行文件旁解析）。启用后 `app/runtime/tools/` 附带下载脚本与清单，可在 NAS 上核对模型集。
- 支持 `parse_method` 类型化文本/公式分节、PDF 大纲、位置标签，以及图片/空表格的本地裁剪与视觉描述（依赖 Ghostscript 与租户视觉模型）。内置引擎转换失败时会记录原因并回退到原生解析/OCR 管线。

```bash
# 远程 docling-serve
export DOCLING_SERVER_URL=http://127.0.0.1:5001
export DOCLING_API_KEY='<optional-secret>'
export DOCLING_TIMEOUT=600
export DOCLING_FORMULA_ENRICHMENT=0

# 可选本地 docling-ml 流水线（默认构建/镜像不含 ONNX Runtime 与模型）
cargo build --release --locked --features postgres-backend,zvec-backend,docling-ml
scripts/fetch-docling-models.sh --models-dir .models --mirror cn
export DOCLING_RS_MODELS_DIR=/path/to/docling/.models

# Docker 可选 docling-ml（模型仍挂载，不打包进镜像）
# docker build --build-arg RAYRAG_DOCLING_ML=1 -t rayrag:docling-ml .
# FPK 可选 docling-ml（可选打包已校验模型）
# RAYRAG_FPK_DOCLING_ML=1 RAYRAG_FPK_DOCLING_MODELS=/path/to/.models fpk/build-fpk.sh

cargo run --bin rayrag -- parse document.pdf --layout-recognize Docling
```

### MinerU

默认关闭。设置 `MINERU_APISERVER` 后，RayRAG 先探测 `HEAD /openapi.json`（5 秒），再向 `POST /file_parse` 提交 `application/pdf` multipart。同时支持 ZIP/content-list 同步协议与 Go 异步任务协议（`GET /tasks/{id}/result`）。`MINERU_API_KEY` 为可选 Bearer；`MINERU_BACKEND` 默认 `pipeline`，当前后端为 `pipeline`、`vlm-engine`、`hybrid-engine`、`vlm-http-client`、`hybrid-http-client`（既有后端名称继续兼容；两个 HTTP 后端需要 `MINERU_SERVER_URL`）。`MINERU_REQUEST_TIMEOUT_SECONDS` 默认 1800，`MINERU_TIMEOUT_SECONDS` / `MINERU_POLL_TIMEOUT_SECONDS` 默认 30。

支持 `parse_method` 类型化 section 与 `mineru_parse_method`、`mineru_lang`、`mineru_formula_enable`、`mineru_table_enable`；ZIP 缺失的图片会用本地 72 DPI 页面裁剪兜底，并交给租户视觉模型描述；支持 PDF 大纲与位置标签。裁剪依赖 Ghostscript。

```bash
export MINERU_APISERVER=http://127.0.0.1:8000
export MINERU_API_KEY='<optional-secret>'
export MINERU_BACKEND=pipeline
export MINERU_REQUEST_TIMEOUT_SECONDS=1800
export MINERU_TIMEOUT_SECONDS=30

cargo run --bin rayrag -- parse document.pdf --layout-recognize MinerU
```

### SoMark / OXR

**SoMark** 默认关闭。私有部署设置 `SOMARK_BASE_URL`；仅设置 `SOMARK_API_KEY` 时使用托管地址 `https://somark.tech/api/v1`。私有地址先做 `HEAD` 探针；托管地址用 `POST /usage` 校验 key。PDF 走 `POST /parse/async` multipart，业务码 `1124` 按十分钟预算指数退避；轮询 `POST /parse/async_check` 直至 `SUCCESS/FAILED`。支持 `SOMARK_IMAGE_FORMAT`、`SOMARK_FORMULA_FORMAT`、`SOMARK_TABLE_FORMAT`、`SOMARK_CS_FORMAT` 与 `SOMARK_ENABLE_*` / `SOMARK_KEEP_HEADER_FOOTER` 等配置；输出 21 种 block 的映射、位置标签、`parse_method` 分节、图片裁剪与视觉描述。超时相关变量：`SOMARK_SUBMIT_REQUEST_TIMEOUT_SECONDS`（默认 60）、`SOMARK_POLL_REQUEST_TIMEOUT_SECONDS`（30）、`SOMARK_SUBMIT_BUDGET_SECONDS`（600）、`SOMARK_POLL_BUDGET_SECONDS`（600）。

**OXR** 默认关闭。设置 `OXR_BASE_URL`（如 `https://free-oxr.somark.ai/api/v1`、`https://free-oxr.somark.cn/api/v1` 或自建）与 `OXR_API_KEY`（免费 API 可用 `dummy`），调用同步 `POST /parse/sync` multipart，发送 `output_formats=markdown` 与 `json`，优先读取 `outputs.markdown`；`OXR_TIMEOUT` 默认 600 秒。`layout_recognize` 支持 `OXR` 与 `<model>@<instance>@OXR`。

```bash
export SOMARK_BASE_URL=http://127.0.0.1:8000/api/v1
export SOMARK_API_KEY='<optional-for-private-deployment>'
export OXR_BASE_URL=https://free-oxr.somark.ai/api/v1
export OXR_API_KEY=dummy

cargo run --bin rayrag -- parse document.pdf --layout-recognize SoMark
cargo run --bin rayrag -- parse document.pdf --layout-recognize OXR
```

### Mistral OCR 与 MonkeyOCRv2

- **Mistral OCR**：`MISTRAL_OCR_API_KEY` 启用，`MISTRAL_OCR_BASE_URL` 默认 `https://api.mistral.ai/v1`，`MISTRAL_OCR_MODEL` 默认 `mistral-ocr-latest`，`MISTRAL_OCR_TABLE_FORMAT` 默认 `html`，`MISTRAL_OCR_KEEP_HEADER_FOOTER` 默认 `0`。支持页范围（按实际 PDF 页数收敛）、`parse_method` 类型化 section、位置标签、PDF 大纲与图片裁剪/视觉描述。
- **MonkeyOCRv2**：`MONKEYOCRV2_SERVER_URL` 或 `parser_config.monkeyocrv2_server_url` 启用；先探测 `/health` 再调用 `/parse`，失败时返回服务连接与模型加载指引。

### 音视频

- **音频**：`/audio/transcriptions` 兼容客户端；DeepSeek 用户把 base 设为 `https://api.deepseek.com` 会自动走 `/v1/tools/asr`，key 回退 `DEEPSEEK_API_KEY`。
- **视频**：需要 `ffmpeg` 与 `ffprobe`；Docker 镜像内置，纯主机/FPK 需安装。缺失时返回安装指引。

## Agent Canvas 执行器

RayRAG 校验并执行 RAGFlow `components` DSL，核心组件包括：

`Begin`、`Agent/Generate/LLM`、`Message`、`Categorize`、`Retrieval`、`TavilySearch`、`TavilyExtract`、`DuckDuckGo`、`Wikipedia`、`Google`、`GoogleScholar`、`GitHub`、`YahooFinance`、`ArXiv`、`PubMed`、`Switch`、`VariableAggregator`、`VariableAssigner`、`StringTransform`、`ListOperations`、`DataOperations`、`DocGenerator/DocsGenerator`、`ExcelProcessor`、`Invoke`、`UserFillUp`，以及运行时宏 `Loop`、`Parallel`。

- **变量与执行**：支持 `sys.*`、`env.*`、`component@field.path` 引用，返回真实执行路径、节点 trace 与结构化 `reference`。不支持的组件会在首个节点运行前明确失败，不会静默降级成普通 prompt 对话。
- **Retrieval**：复用生产 ACL、知识库 embedding selector、混合检索、可选 reranker、手工 metadata filter、top-N/top-K 与文档聚合；未指定 dataset 时回退 Agent/请求绑定的 KB。Memory、KG、跨语言、children/TOC 扩展和自动 metadata 条件尚未接入，保存 DSL 时会明确拒绝。
- **DSL 迁移**：旧版 `Splitter`、`HierarchicalMerger`、`PDFGenerator` 会迁移为 `TokenChunker`、`TitleChunker`、`DocGenerator`，同步重写组件 ID、拓扑与变量引用；旧版无 `components` 的记录继续使用 `prompt_template` 兼容路径。
- **Agent/Generate/LLM**：兼容缺省 `{sys.query}`、标量 prompt 与 `[{role,content}]` prompt；系统提示只发送一次，历史默认保留 13 轮并按 `message_history_window_size * 2` 截断；采样参数支持 `*Enabled` 开关与 `max_tokens=0`（不覆盖）；结构化输出可按 JSON schema 重试与清理 JSON fence，失败进入 `_ERROR` 或 `exception_default_value`。节点级 `llm_id`/视觉输入、通用 JSON repair、template kwargs、thinking、exception-goto 等尚未接入。
- **工具调用（ReAct）**：校验 `{component_name,name,params}` 工具对象，把 Retrieval、TavilySearch、TavilyExtract、DuckDuckGo、Wikipedia、Google、GoogleScholar、GitHub、YahooFinance、ArXiv、PubMed 等工具按 DSL 顺序编号为 `_idx`，通过 `tools`/`tool_choice=auto` 发送；模型返回的 `tool_calls` 会连同 assistant 消息和逐项 `tool` 结果续接，达到 `max_rounds` 后追加 `Exceed max rounds` 并做一次无 tools 的兜底生成。MCP、ExeSQL 等远程工具、嵌套 Agent、同轮并行调度、artifact/citation 与真实 token delta 流尚未接入；包含这些工具的画布会在运行前明确拒绝。
- **国内连接器**：Bing（`bing`）、百度（`baidu`）、博查（`bocha`）、腾讯财经（`tencentfinance`）、百度学术（`baiduscholar`）、东方财富（`eastmoney`）、金十（`jin10`）、和风天气（`qweather`）、SearXNG（`searxng`）已注册为 Canvas/Agent 工具并统一输出 `title/link/snippet` 形状；均直连（禁用环境代理）、有界超时与响应体。百度系遇安全验证页返回明确错误供重试/切换；维基百科内置 `zh`/`yue` 语言预设。Google 搜索使用 SerpApi（`SERPAPI_API_KEY`）。
- **Message**：支持 `content` 数组、v1 标量与 Go v2 `text` 别名；Jinja 沙箱处理条件、循环、过滤器与 fail-soft 显示；识别 `{doc_id,filename,mime_type}` 下载描述符并发布到节点 `downloads`；保存/编译时拒绝空集合、非字符串选项和非布尔 `stream`。附件导出（markdown/html/pdf/docx/xlsx）、Excel 数值转换、组件级异步生成流、TTS 与 memory save 尚未接入。
- **Invoke**：支持 GET/POST/PUT，URL/参数/header 可解析 `sys/env/component@path` 变量（header 兼容单花括号）；JSON 模式恢复字符串化 JSON；GET 用 query，POST/PUT 用 JSON 或 formdata；禁用 redirect 与环境代理，节点/请求双层超时，16 MiB 响应上限；全部 DNS 结果须为公网地址并固定到已校验 IP（代理模式仅允许公网字面 IP），SSRF 拒绝写 `_ERROR="URL not valid"`，普通错误按 `max_retries + 1` 与 `delay_after_error` 重试。DELETE、status/body/headers envelope 与 OpenTelemetry 尚未接入。
- **Loop / Parallel / UserFillUp**：Loop 支持基于 `parentId` 的 body、回边停止、AND/OR 终止条件、类型化变量操作、Switch 分支与 `ExitLoop`；`maximum_loop_count` 不满足时返回可区分错误，0 使用 1,024 次安全上限。Parallel 支持 fan-out、`item/index` 注入、`max_concurrency` 顺序/并发与按输入下标聚合。`UserFillUp` 返回 `waiting_for_user` 与不透明 `resume_token`，把完整 scheduler cursor 与 Canvas 状态保存到 `agent_checkpoints.json`（启用 PostgreSQL backend 时同步进入快照）；同一 `conversation_id` 的下一请求原子 claim，过期/不匹配 token、并发二次 claim 或等待期间 DSL 变化返回 HTTP 409。嵌套 Loop/Parallel、多叶子单次提交与逐项流尚未接入。
- **流式执行**：`POST /api/v1/agents/{id}/completions` 的 `stream: true` 返回扁平 SSE envelope（`workflow_started`、逐节点 `node_started/node_finished`、`message/message_end`、`workflow_finished`，以 `data: [DONE]` 收尾）；恢复流不重发 `workflow_started`。省略 `stream` 仍返回原 JSON。
- **组件细节**：
  - `Begin`：`conversational`/`task`/`Webhook` 模式、显式 runtime inputs、单字段 question fallback 与 scalar/object descriptor。
  - `StringTransform`：split 支持多个字面分隔符并保留空片段；merge 用首个分隔符连接数组。
  - `ListOperations`：`nth/head/tail/filter/sort/drop_duplicates`，兼容旧 DSL 的 `topN` 别名，支持正负索引与稳定多字段排序。
  - `DataOperations`：`select_keys/literal_eval/combine/filter_values/append_or_update/remove_keys/rename_keys`，兼容字符串 query、Go CSV 与表单形态；支持 Python `True/False/None` 与前导小数。
  - `ExcelProcessor`：`read/merge/transform/output` 与 `write` 别名，支持 CSV/XLSX 全部/首个/具名工作表、concat/outer join 与多工作表 XLSX/CSV 输出，输入与输出受 16 MiB 上限。
  - `DocGenerator`：支持 `pdf/docx/txt/markdown/html`、字号与开关校验；PDF 由 lopdf 生成 A4 页面、Unicode ToUnicode、页眉页脚、水印与页码；DOCX 由 ZIP+OOXML 生成段落、字体、页眉页脚、水印与时间戳。
  - `Categorize` 等其余组件按 RAGFlow DSL 形状执行；未声明能力仍以明确错误拒绝。

## Memory 数据与任务

Memory REST 查询保留 `agent_id`、`memory_id` 可重复传参与单参数逗号分隔两种形式；`page_size`、`limit`、`top_n` 公开上限均为 100。消息持久身份为 `(memory_id,message_id)`，FIFO 驱逐、upsert 与快照持久化在同一可回滚 mutation 内完成。配置支持 `permissions=me|team`、5 MiB 默认 / 10 MiB 上限、FIFO 与 `temperature=0.5`；创建时按类型持久化默认 prompt，类型变更仅在旧值仍为旧默认且请求未显式提交 prompt 时切换。

新增消息采用 RAW-first 异步合同：请求线程完成 RAW embedding 与持久化，随后发布持久 `task_type=memory`；worker 调用 Chat/image2text 模型将合法 JSON 抽取为 semantic/episodic/procedural 子消息，批量 embedding 后以 `source_id=RAW id` 原子保存。非法 JSON 视为空抽取成功；合法 JSON 的结构错误令任务失败但 RAW 保留。任务可跨重启恢复，staging 状态仅在 RAW 与 Memory 都存在时发布；失败公开为 `progress=-1`。当前实现保留“自定义 prompts 不参与抽取”的行为。

页面路由：`/memories`、`/memory/memory-message/:id`、`/memory/memory-setting/:id`，支持列表搜索/筛选/分页/CRUD、消息展开与启用/遗忘、基础/模型/容量/权限配置；三个公开 HTML shell 不预嵌租户业务数据，数据由鉴权 API 加载。

## 密码传输与 TLS

RAGFlow 的 `conf/private.pem` / `conf/public.pem` 是登录、注册、改密的 RSAES-PKCS1-v1_5 密码封装对。RayRAG 不复制公开已知的私钥；需要兼容 `base64(RSA(base64(UTF-8 password)))` wire 时，生成部署专用的至少 2048-bit RSA PKCS#1/PKCS#8 私钥，以只读 secret 挂载并设置：

```bash
RAYRAG_PASSWORD_PRIVATE_KEY_FILE=/run/secrets/rayrag-password-private.pem
```

启动时解析并校验私钥，派生 SPKI 公钥；客户端可匿名读取 `GET /api/v1/system/password-public-key`。注册、登录、自助改密与管理员创建/重置用户均接受密文，同时保留明文回退。未设置该变量时密码为普通 JSON 字段；默认 Compose 暴露 HTTP，只适合本机/受信网络，生产部署需在反向代理终止 HTTPS。落盘只保存带随机盐的 Argon2id 哈希。

## 解析任务历史

`GET /api/v1/pipeline/operation-logs?kb_id=<id>&operation_status=done,failed&page=1&page_size=20` 可按知识库、状态、任务类型、关键词与时间筛选持久化操作历史。

## 数据源

数据源页面支持 40 个连接器来源（WebDAV、S3、R2、Azure Blob、Google Cloud Storage、OCI Storage、Notion、语雀、飞书、钉钉、钉钉 AI 表格、腾讯文档、微信文档、Confluence、Box、Dropbox、OneDrive、SharePoint、GitLab、GitHub、Bitbucket、Slack、Discord、Teams、Jira、Asana、Airtable、Salesforce、Zendesk、Moodle、RSS、IMAP、Gmail、Outlook、Google Drive、MySQL、PostgreSQL、BigQuery、REST API、SeaFile），另有本地目录来源。

- **WebDAV 与本地目录**：递归同步配置目标下的所有子目录并保留原始字节；重复同步幂等，名称与内容哈希都未变化的文件计入 `unchanged`。
- **批量与大小限制**：`RAYRAG_CONNECTOR_BATCH_LIMIT_BYTES` 控制单次同步批次（默认按当前可用内存的 1/4 自适应），数据源 `timeout` 约束整次运行；`BLOB_STORAGE_SIZE_THRESHOLD`（默认 0=不限制）与更优先的 `RAYRAG_CONNECTOR_MAX_FILE_BYTES` / 单数据源 `config.max_file_size_mb` 控制单文件大小；`RAYRAG_CONNECTOR_BODY_LIMIT_BYTES` 默认 0（不限制）。
- **WebDAV 递归保护**：`RAYRAG_WEBDAV_MAX_DEPTH` 默认 512，`RAYRAG_WEBDAV_MAX_DIRECTORIES` 默认 100000；超限会写入同步日志的失败原因。
- **隐藏文件**：`RAYRAG_CONNECTOR_INCLUDE_HIDDEN` 默认 0；`.git/.svn`、`node_modules` 与缓存目录始终跳过；可由数据源 `config.include_hidden` 覆盖。
- **HTTPS 自签名**：连接私网 IP、单标签主机名或 `.local/.lan/.home/.internal` 主机时自动接受 NAS 自签名证书；公网主机保持完整校验。`RAYRAG_WEBDAV_ALLOW_INSECURE_TLS=1` 可对其他主机放宽。
- **Box OAuth**：`/api/v1/connectors/box/oauth/web/{start,callback,result}`；配置 `BOX_OAUTH_TOKEN_URL` 时执行真实令牌交换，否则持久化授权码原文。
- **Azure Blob**：数据源未单独填写 token 时回退 `SAS_TOKEN`（可带或不带前导 `?`）。

## 聊天渠道（Chat channels）

用户设置侧边栏的 **Chat channels（聊天渠道）** 页面（`/user-setting/chat-channel`）保存机器人凭据并随服务启动适配器。记录持久化到 `chat_channels.json`（位于静态目录上一级，随数据卷保存），按用户/租户隔离；接口为 `GET/POST /api/v1/chat-channels`、`GET/PATCH/DELETE /api/v1/chat-channels/{id}`、`GET /api/v1/chat-channels/{id}/runtime`（仅 WhatsApp）。

- **内置运行适配器（9 个）**：`webhook`、`feishu`、`dingtalk`、`discord`、`line`、`qqbot`、`telegram`、`wecom`、`whatsapp`。页面卡片对齐 RAGFlow 共 23 种平台；当前未内置 builder 的平台可以保存配置，但启动时会记录 `no builder registered for channel ...` 并跳过，其余渠道不受影响。
- **配置**：`RAYRAG_CHANNELS_CONFIG`（完整 JSON，优先级高于单项变量，形如 `{"channels":{"feishu":{"enabled":true,"app_id":"...","app_secret":"..."}}}`；非法 JSON 记录 warning 并回退单项变量）或各平台单项环境变量；页面保存的记录在启动时按 `account_id = 记录 id`、凭据取 `config.credential` 启动。同一平台所需凭据/地址齐全才启用；Webhook 还需 `callback_url`。页面保存的 `chat_channel` 记录由后台每 10 秒按平台+凭据指纹协调：修改凭据自动重启对应账号，删除记录自动停止；环境变量配置修改仍需重启服务生效（WhatsApp 运行时快照除外）。渠道启动/停止失败按渠道隔离记录日志，不会中断 API 服务。
- **环境变量**：`RAYRAG_CHANNELS_CONFIG`；`RAYRAG_WEBHOOK_CALLBACK_URL` / `RAYRAG_WEBHOOK_TOKEN`；`RAYRAG_FEISHU_APP_ID` / `RAYRAG_FEISHU_APP_SECRET` / `RAYRAG_FEISHU_DOMAIN`；`RAYRAG_TELEGRAM_BOT_TOKEN` / `RAYRAG_TELEGRAM_BASE_URL`；`RAYRAG_DISCORD_BOT_TOKEN` / `RAYRAG_DISCORD_BASE_URL`；`RAYRAG_DINGTALK_CLIENT_ID` / `RAYRAG_DINGTALK_CLIENT_SECRET` / `RAYRAG_DINGTALK_SESSION_WEBHOOK` / `RAYRAG_DINGTALK_SIGN_SECRET`；`RAYRAG_LINE_CHANNEL_SECRET` / `RAYRAG_LINE_CHANNEL_ACCESS_TOKEN`；`RAYRAG_QQBOT_APP_ID` / `RAYRAG_QQBOT_CLIENT_SECRET` / `RAYRAG_QQBOT_BASE_URL`；`RAYRAG_WECOM_CORP_ID` / `RAYRAG_WECOM_AGENT_ID` / `RAYRAG_WECOM_SECRET` / `RAYRAG_WECOM_TOKEN` / `RAYRAG_WECOM_AES_KEY` / `RAYRAG_WECOM_BOT_ID`；`RAYRAG_WHATSAPP_GATEWAY_BASE_URL`（旧别名 `RAYRAG_WHATSAPP_GATEWAY_URL`）/ `RAYRAG_WHATSAPP_GATEWAY_TOKEN`。默认端点：Telegram `https://api.telegram.org`、Discord `https://discord.com/api/v10`、QQ Bot `https://api.sgroup.qq.com`、WhatsApp 网关 `http://127.0.0.1:3005`。
- **入站回调**（平台回调不需要 RayRAG API token；未运行对应账号时返回 404）：
  - `POST /api/v1/channels/{platform}/{account_id}/inbound`、`.../callback`（企业微信另支持 `GET` 做 URL 验证）、`.../webhook`、`.../events`、`.../event`（平台通用单数事件路径）；
  - `POST /api/v1/channels/webhook/{account_id}/inbound`（通用 Webhook JSON）；
  - `POST /api/v1/channels/feishu/{account_id}/event`（飞书 URL challenge 与 v2.0 消息事件，无需 API token）。
  - 适配器按平台协议校验入站：LINE 签名、企业微信 AES 与 `msg_signature`、Telegram `X-Telegram-Bot-Api-Secret-Token`、钉钉 timestamp+sign、WhatsApp `X-Hub-Signature-256`、飞书 Verification Token 或 Encrypt Key 签名+AES-256-CBC 解密、Discord/QQBot Ed25519；未配置校验凭据的入站请求按 fail-closed 拒绝（错误信息说明需配置的字段）。原始载荷归一化为 `IncomingMessage`；出站通过 `send_text` / `send_markdown` 合同。
- **WhatsApp 外部网关**：本仓库不内置 `gateway-node`；`WHATSAPP_GATEWAY_COMMAND`（支持引号与转义的空格分隔命令行；命令为空时只记录一次 warning）、`WHATSAPP_GATEWAY_WORKDIR`（默认 `src/channels/whatsapp-gateway`）、`WHATSAPP_GATEWAY_ENABLED`（默认 `true`）控制外部进程；有 WhatsApp 账号运行/停止时自动拉起/停止。`GET /api/v1/chat-channels/{id}/runtime` 返回网关状态/二维码快照，未启动时为 `waiting`。
- **消息路由与自动回复**：服务启动时注册生产消息处理器；入站消息按渠道记录/环境配置查找目标 Agent——`config.agent_id`（也接受 `agentId`/`agent`；非 WeCom 平台也接受 `config.credential.agent_id`；WeCom 的 `agent_id` 是公司应用 Agent ID，不作为目标），记录的 `chat_id` 若指向已存在 Agent 也作为候选；环境配置可用 `channels.<platform>.accounts.<id>.agent_id` 或平台级 `agent_id`。未配置目标且无候选时：若 `LLM_*` 或租户默认对话模型已配置，回退内置 `default` Agent，否则回复 `This bot is not connected to an agent target yet.`。找到目标后以非流式调用 Agent 完成接口，按 `(account_id, chat_id, sender_id)` 复用会话；成功把 `answer` 发回渠道（空答复返回明确提示），失败记录日志并回复 `Sorry, this bot could not process your message right now.`；目标不存在或无权限时记录 warning 并尝试后续候选/回退。页面用于管理凭据，Agent 绑定可通过环境配置或 `PATCH /api/v1/chat-channels/{id}` 的 `config.agent_id` / `chat_id` 设置。
- **传输边界**：Discord/QQ Bot 的 gateway WebSocket 与微信智能机器人 WebSocket 传输未内置，事件需由外部转发到上述入站回调路径（或由适配器返回明确错误）；当前支持的是各平台 webhook/callback 模式与 WhatsApp 外部网关模式。2026-12-30 起 Discord 入站支持 `public_key`（Ed25519，Developer Portal 应用公钥，支持 PING `{"type":1}`）与 QQBot 入站 Ed25519（公钥由 `client_secret` 按官方规则派生）；飞书支持 Encrypt Key 加密事件。

## UI 与 OpenAI 兼容层

### UI

16 个页面（dashboard、知识库 Knowledge Base、Search、Chat、Agent、Files、Skills、Memories、Model providers、Data sources、System、Admin、API、API docs、Login、404 等），按 RAGFlow 层级组织；知识库支持上传/解析、切片编辑、知识图谱、检索测试与日志；Model providers 页面展示 71 个可直接添加的提供商卡片（含本机运行时与 OCR 服务；内置模型目录收录 73 家提供商、1009 条模型记录，按模型名去重 1008 个）；Data sources 页面展示 40 种来源；用户设置侧边栏含 Chat channels（聊天渠道）页面。

### OpenAI 兼容层

- 鉴权：`Authorization: Bearer <API key>`；API Key 在 `API` 页面生成（`/api/v1/system/api_keys`）。`/v1/` 路径受鉴权中间件保护。
- `POST /v1/chat/completions`：`messages` 支持字符串或 content parts 数组；`model` 必填，可传 `/v1/models` 返回的 `model@instance@provider` 选择器（也支持省略实例的 `model@provider`），虚拟 id `rayrag-v1` 或字面量 `model` 使用默认模型（无租户对话模型的纯环境变量部署可用任意名称回退 `LLM_*`）；支持 `stream: true`（OpenAI chunk 字段 `id/object/created/model/choices/usage`、`stream_options.include_usage`）、`tools`/`tool_choice`（按名称指定的函数必须存在于 `tools`，否则本地返回参数错误 `Tool choice '<name>' not found in 'tools' parameter.`；`tool_choice=none` 会清空工具定义，但带工具历史的请求仍进入工具协议以通知上游禁用内置工具）、assistant `tool_calls`、`role=tool` 与 `tool_call_id`；错误返回 OpenAI `{error:{message,type,param,code}}` 与对应 HTTP 状态码。
- `POST /v1/embeddings`：字符串或数组 `input`，`encoding_format` 为 `float`（默认）或 `base64`；省略 `model` 使用默认 embedding 模型。
- `POST /v1/rerank`：`query`、`documents`、可选 `top_n`（正整数，缺省返回全部）；响应含 `index`、`relevance_score`，提供商上报时附带 `usage`。
- `GET /v1/models`：租户对话模型选择器（空 `model_info` 实例展开工厂目录模型）与虚拟 `rayrag-v1`。
- 兼容旧别名：`/api/v1/openai/models`、`/api/v1/embeddings`、`/api/v1/rerank`；`/api/v1/chat/completions` 是 RAG 指南的三模式接口（`{code,message,data}` 包装），不走 OpenAI 形状。无 session/chat_id 的 `/api/v1/chat/completions` 请求按 `llm_id` / `chat_model` → 租户默认对话模型 → 部署级 `LLM_*` 解析模型；有 session 时按请求的 `llm_id` / `chat_model` → 会话/应用绑定的 `llm_id` 解析。

### 聊天与检索功能

- 聊天 SSE 流式（打字机效果、推理模型思考占位、引用卡片）；搜索支持多 KB 融合检索、重排与相关搜索；知识图谱可视化；编译模板执行（RAPTOR 树与知识编译超图）；GraphRAG；SearXNG 自托管接入；`RAYRAG_NO_FSYNC=1` 容器性能开关。
- **混合检索与排序**：JSON 索引提供 BM25 关键词打分（`k1=1.2`、`b=0.75`）与向量相似度融合；全文查询支持段落/短语匹配（`paragraph` / `MatchTextExpr`）与字段权重；`rank_feature` 组合标签特征余弦与 chunk pagerank。
- **标签集与标签检索**：使用 `Tag` 解析方法的知识库作为标签集（每 chunk 是描述–标签对，支持 XLSX/CSV/TXT）；其它知识库通过 `parser_config.tag_kb_ids` 引用。解析任务调用 `tag_content` 为 chunk 写入 `tag_feas`；检索/聊天用 `tag_query` 按同一标签集给查询打标签并加权（`topn_tags`）。聊天默认值可用 `RAYRAG_CHAT_TAG_KB_IDS`（逗号分隔）与 `RAYRAG_CHAT_TOPN_TAGS`（默认 3）设置；知识库 Tags 视图与 `GET/DELETE/PUT /api/v1/datasets/{id}/tags` 支持标签聚合、删除与重命名（改动会同步写回索引快照）。

## GraphRAG v3.3.0

知识库 Configuration 可启用实体/关系抽取并选择 Light、Global、Local、DRIFT 或 RAGFlow General 模式。构建阶段可按需生成社区报告，使用 `leiden-rs` 0.8.1 的 hierarchical Leiden 逐层聚合并持久化到 `graphrag.json`；算法拒绝输入时回退确定性 Louvain。`POST /api/v1/datasets/{id}/graphrag/query` 的 Global 模式直接做报告排序与 grounded 回答；配置 embedding 模型时持久化报告与实体/关系向量，Global/DRIFT 使用余弦排序，Local/DRIFT 在未向量化时回退词法排序。响应含 `graphrag_version: "3.3.0"`、`method` 与 `community_reports` 数量。并发与错误预算由 `MAX_CONCURRENT_PROCESS_AND_EXTRACT_CHUNK`（默认 10）、`GRAPHRAG_MAX_ERRORS`（默认 3）与 `MAX_CONCURRENT_CHATS`（默认 10）控制。

实体/关系抽取采用“LLM + 本地 NER”双路：LLM 抽取（含 gleanings）之外，内置本地管线执行分词 → 词性 → 实体识别 → 依存关系 → 类型化关系（多跳推理、否定过滤、置信度、共现与去重），按 `entity_types` 过滤后合并到抽取结果；LLM 记录优先，重复实体/关系被去重，新增项在 debug 日志计数。本地后端覆盖英文与中文，其他语言回退共享关系表与词典 NER；不下载也不依赖 spaCy 模型（规则/词典启发式，召回与精度低于外部模型，需要更高召回时配置 LLM 抽取）。文档级 GraphRAG 检查点（含 Light 构建使用）也仅用本地 NER 构建图中实体与关系，并填充描述与来源 chunk id 供社区报告使用。

## 向量存储与 PostgreSQL

### zvec 0.9.0

- `zvec-rust` 锁定 git tag `v0.9.0`，native 库取同名 release 预编译包；构建时 `ZVEC_LIB_DIR` 指向含 `libzvec_c_api.so`、`TARGET` 与 `data/jieba_dict/` 的目录，该路径写入二进制 RUNPATH，运行时无需再设 `LD_LIBRARY_PATH`。
- `RAYRAG_ZVEC_DIR` 默认 `./zvec-data`；`RAYRAG_EMBEDDING_DIMENSION` 默认 `384`；`RAYRAG_ZVEC_MAX_BUFFER_BYTES` 默认 64 MiB。
- 默认构建启用 `postgres-backend,zvec-backend`；未设置 `RAYRAG_VECTOR_BACKEND` 时，启用 `zvec-backend` 的构建使用 zvec，否则回退 JSON；显式设置 `zvec` 但未编译该特性时启动失败，不会静默回退。
- 服务端启用 zvec 后，HTTP 文档解析、文档删除、手工 chunk CRUD 与反馈权重更新在同一提交边界内同步 JSON 混合索引与 zvec；zvec 按知识库创建独立 collection；启动时以 JSON 为真源全量对账并清理陈旧主键。JSON 仍负责 BM25、metadata filter 与 rank feature。
- Docker 与 FPK 的 x86_64 构建包含按 x86-64-v2（SSE4.2/POPCNT）基线与运行时 AVX2/AVX-512 分发的 zvec 库；无 zvec 的 `rayrag-json` 后备二进制可通过 `RAYRAG_FORCE_JSON=1` 或 `RAYRAG_FPK_FORCE_JSON=1` 强制使用。

### PostgreSQL 18.7 状态镜像

PostgreSQL 保存 RayRAG JSON 状态快照，zvec 仍负责向量索引；本地原子文件是运行真源，数据库是恢复副本。

```bash
cp .env.example .env
# 设置 RAYRAG_POSTGRES_PASSWORD
docker compose --env-file .env up -d postgres
cargo run --bin rayrag -- serve
```

- 启动执行 `SELECT VERSION()`；`RAYRAG_POSTGRES_REQUIRED_VERSION=18.7` 时版本不匹配拒绝启动。
- 快照写入使用 PostgreSQL `ON CONFLICT` 原子 upsert 与按快照键的事务级 advisory lock；校验和不一致时拒绝恢复损坏数据。
- `rayrag serve` 读取 `RAYRAG_PORT`、`RAYRAG_STATIC_DIR` 与项目根目录 `.env`；优先级为 `--port` > `.env` `RAYRAG_PORT` > 9380。

## 环境变量速查

完整模板与逐项说明见 `.env.example`；修改 `.env` 后需重启服务（首次登录引导页会写回同一文件）。以下为常用参数与默认值。

### 服务与存储

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAYRAG_PORT` | `9380` | Web 端口；FPK 默认 `9395` |
| `RAYRAG_TIMEZONE` | `Asia/Shanghai` | 容器/服务本地时区 |
| `RAYRAG_STATIC_DIR` | `web/static` | 静态 UI 与状态文件目录 |
| `RAYRAG_ENV_FILE` | `/app/.env` | 引导页写回的 env 文件（Compose 挂载） |
| `RAYRAG_VECTOR_BACKEND` | `zvec` | `zvec` 或 `json` |
| `RAYRAG_ZVEC_DIR` | `./zvec-data` | zvec 数据目录 |
| `RAYRAG_EMBEDDING_DIMENSION` | `384` | 向量维度 |
| `RAYRAG_ZVEC_MAX_BUFFER_BYTES` | `67108864` | 单集合写缓冲上限（64 MiB） |
| `RAYRAG_POSTGRES_URL` | `postgresql://admin:admin@127.0.0.1:5432/rayrag` | PostgreSQL 元数据/快照库 |
| `RAYRAG_POSTGRES_USER` / `RAYRAG_POSTGRES_PASSWORD` | `admin` / `admin` | Compose 数据库角色（首个管理员改密后同步） |
| `RAYRAG_POSTGRES_REQUIRED_VERSION` | `18.7` | 最低/要求版本 |
| `RAYRAG_POSTGRES_NAMESPACE` | `default` | 快照命名空间 |
| `RAYRAG_POSTGRES_PORT` | `5432` | 宿主机映射端口（状态页展示） |
| `RAYRAG_MEMORY_LIMIT` | `6g` | Compose 容器内存上限 |
| `RAYRAG_CMD_TIMEOUT` | `7200` | 统一命令/外呼超时上限（秒） |
| `RAYRAG_NO_FSYNC` | 未设置 | `1` 跳过 fsync，提升 overlay 上传性能 |
| `RAYRAG_ADVERTISE_HOST` / `RAYRAG_ADVERTISE_PORT` | `127.0.0.1` / `9380` | 管理控制台展示地址 |
| `RAYRAG_CORS_ORIGIN` | 未设置 | 浏览器跨域来源；未设置不挂载 CORS |

### 模型与生成

| 变量 | 默认值 | 说明 |
|---|---|---|
| `LLM_API_BASE` / `LLM_API_KEY` / `LLM_MODEL` | 未设置 | 对话模型（OpenAI 兼容） |
| `EMBED_API_BASE` / `EMBED_API_KEY` / `EMBED_MODEL` | 未设置 | 向量模型 |
| `RERANK_API_BASE` / `RERANK_API_KEY` / `RERANK_MODEL` | 未设置 | 重排模型 |
| `RAYRAG_MODEL_TIMEOUT` | `300` | 公网模型请求总超时（秒，1..1800）；本地/局域网端点不设超时 |
| `LLM_TIMEOUT_SECONDS` | `600` | 远端 LLM 超时（优先于 `RAYRAG_MODEL_TIMEOUT`） |
| `LLM_MAX_RETRIES` / `LLM_BASE_DELAY` | `5` / `2.0` | 仅 429/5xx 重试；延迟约 `LLM_BASE_DELAY * uniform(10,150)` 秒 |
| `OLLAMA_KEEP_ALIVE` | `-1` | Ollama 模型驻留秒数（-1 常驻） |
| `RERANK_TOKEN_LIMIT_MODE` | `truncate` | `truncate` / `passthrough` / `raise_error` |
| `RAYRAG_EMBED_BATCH_SIZE` | `8` | 单次 embedding 请求分块数（1..256） |
| `RAYRAG_HTTP_BODY_LIMIT_BYTES` | `33554432` | 单次 HTTP 响应体上限（32 MiB） |
| `RAYRAG_ASR_API_BASE` / `RAYRAG_ASR_MODEL` | 未设置 / `whisper-1` | 音频转写 |
| `RAYRAG_TTS_API_BASE` / `RAYRAG_TTS_MODEL` / `RAYRAG_TTS_VOICE` | 未设置 / `tts-1` / `alloy` | 语音合成 |
| `RAYRAG_CHAT_TAG_KB_IDS` / `RAYRAG_CHAT_TOPN_TAGS` | 未设置 / `3` | 聊天默认标签知识库（逗号分隔的 KB ID，留空不启用标签检索）与每条查询保留标签数 |
| `RAYRAG_CHAT_FULL_QUESTION` / `RAYRAG_CHAT_MULTI_QUERIES` / `RAYRAG_CHAT_MULTI_QUERIES_TOP_K` / `RAYRAG_CHAT_CITATION_PLUS` / `RAYRAG_CHAT_REFLECT` / `RAYRAG_CHAT_REFLECT_REGENERATE` | 关闭 / 关闭 / `0` / 关闭 / 关闭 / 关闭 | 聊天增强开关：问题重写、多查询扩展及其条数、引用增强、反思、反思后重生成 |
| `RAYRAG_CHAT_TOP_K` / `RAYRAG_CHAT_VECTOR_WEIGHT` | `4` / `0.5` | 聊天检索条数与混合检索向量权重（0 纯关键词、1 纯向量） |
| `DEEPSEEK_WEB_SEARCH` / `DEEPSEEK_READ_URL` / `DEEPSEEK_SAFETY_CHECK` / `DEEPSEEK_THINKING` | `0` / `0` / `high`（模板示例 `enabled`） | deepseek-flash 应用 API 开关；thinking 未设置时跟随对话 reasoning 开关 |
| `HF_ENDPOINT` | 未设置 | 本地 Candle 嵌入模型下载端点（默认依次尝试 huggingface.co / hf-mirror.com） |

模型类型与工厂：目录类型标签为 chat / embedding / rerank / image2text（视觉/CV）/ tts / speech2text（ASR）/ ocr。TTS 工厂支持 Fish Audio、Qwen/DashScope、智谱与 OpenAI 兼容 `/audio/speech`（StepFun、SiliconFlow、GPUStack、Xinference、Ollama 变体）；ASR 工厂支持 GreenPT、Qwen/DashScope（含 Fun-ASR）、智谱、腾讯云及 OpenAI 兼容 `/audio/transcriptions`（GPUStack、Xinference、FunASR 等变体）；CV 路由到 `VisionClient`（Anthropic/Bedrock/Azure/Responses）或 `OpenAiCvModel`（支持多图与视频帧描述）；OCR 工厂复用 MinerU、PaddleOCR、OpenDataLoader、SoMark、Mistral OCR 解析客户端，缺少配置或未知提供商在调用时返回可读错误；chat_model 的原生协议（Anthropic Messages、OpenAI Responses、Bedrock Converse、Vertex）对非 DeepSeek 请求不发送生成上限字段（遵循上游策略，由提供方默认上限决定）；`tool_decorator` 导出 `FunctionTool`/`FunctionToolSession` 及工具参数 schema 生成、文档注释解析能力（含单工具超时覆盖），供模型工具调用层使用。

### 上传、连接器与任务

| 变量 | 默认值 | 说明 |
|---|---|---|
| `MAX_CONTENT_LENGTH` | `1073741824` | 请求体/单文件上限（1 GiB） |
| `RAYRAG_MAX_UPLOAD_BYTES` | 未设置 | 单文件上限覆盖；`0` 取消限制 |
| `QUART_BODY_TIMEOUT` | `600` | 上传请求体读取空闲超时（秒） |
| `RAYRAG_CONNECTOR_BATCH_LIMIT_BYTES` | 自适应 | 单次同步批次内存预算（默认可用内存的 1/4） |
| `RAYRAG_CONNECTOR_BODY_LIMIT_BYTES` | `0` | 连接器单次下载上限；0 不限制 |
| `BLOB_STORAGE_SIZE_THRESHOLD` | `0` | 数据源单文件大小上限；0 不限制 |
| `RAYRAG_CONNECTOR_MAX_FILE_BYTES` | 未设置 | 优先于 `BLOB_STORAGE_SIZE_THRESHOLD` 的单文件上限 |
| `RAYRAG_WEBDAV_MAX_DEPTH` / `RAYRAG_WEBDAV_MAX_DIRECTORIES` | `512` / `100000` | WebDAV 递归上限 |
| `RAYRAG_WEBDAV_ALLOW_INSECURE_TLS` | 未设置 | `1` 允许任意主机自签名证书 |
| `RAYRAG_CONNECTOR_INCLUDE_HIDDEN` | `0` | 是否同步隐藏文件 |
| `RAYRAG_MAX_CONCURRENT_TASKS` | 自适应 | 文档任务并发上限；优先于 `MAX_CONCURRENT_TASKS` |
| `MAX_CONCURRENT_TASKS` | 自适应（模板示例 `5`） | RAGFlow 兼容并发上限 |
| `TASK_MAX_LOG_LENGTH` | `3000` | 任务进度日志最大字符数 |
| `MAX_FILE_NUM_PER_USER` | `0` | 单用户文档数上限；0 不限制 |
| `PIPELINE_OPERATION_LOG_LIMIT` | `1000` | 每知识库保留的操作日志条数 |
| `RAPTOR_MAX_ERRORS` | `3` | RAPTOR 构建允许的累计错误数 |
| `MAX_CONCURRENT_PROCESS_AND_EXTRACT_CHUNK` | `10` | GraphRAG 抽取并发 |
| `GRAPHRAG_MAX_ERRORS` | `3` | 单文档抽取错误预算 |
| `MAX_CONCURRENT_CHATS` | `10` | GraphRAG 全局聊天并发 |
| `MAX_CONCURRENT_CHUNK_BUILDERS` | `1` | embedding 批次并发数 |
| `COMPONENT_EXEC_TIMEOUT` | `600` | Agent 组件执行超时（可按组件覆盖） |
| `RAYRAG_PDF_STREAM_LIMIT_BYTES` | `67108864` | PDF 流解码/字体/文本输出上限（64 MiB） |
| `RAYRAG_PDF_RENDER_BUDGET_BYTES` | `536870912` | 单文档本地页面渲染累计 PNG 字节预算（512 MiB；正整数生效） |

### 解析器与工具

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAYRAG_OCR_PROVIDER` | 空 | 外部 OCR：`proxy` / `paddleocr` / `deepseek` / `opendataloader` / `legacy` |
| `RAYRAG_OCR_BASE_URL` | `http://127.0.0.1:8097` | OCR 代理/DeepSeek OCR 基础地址 |
| `RAYRAG_OCR_API_KEY` / `RAYRAG_OCR_RICH_LAYOUT` | 未设置 / `0` | OCR 凭据与版面 figure 输出 |
| `PADDLEOCR_BASE_URL` / `PADDLEOCR_ALGORITHM` | `https://paddleocr.aistudio-app.com` / `PaddleOCR-VL` | PaddleOCR 服务与算法 |
| `PADDLEOCR_ACCESS_TOKEN` / `PADDLEOCR_REQUEST_TIMEOUT_SECONDS` | 未设置 / `600` | PaddleOCR 令牌与超时 |
| `DOCLING_SERVER_URL` / `DOCLING_API_KEY` / `DOCLING_TIMEOUT` | 未设置 / 未设置 / `600` | 远程 docling-serve（本地引擎无需） |
| `DOCLING_FORMULA_ENRICHMENT` | `0` | CodeFormulaV2 公式增强 |
| `DOCLING_RS_MODELS_DIR` / `DOCLING_CODE_FORMULA_DIR` | 未设置 | `docling-ml` 本地模型目录 / CodeFormulaV2 模型目录 |
| `DOCLING_LAYOUT_ONNX` / `DOCLING_TABLEFORMER_ENCODER/DECODER/BBOX` / `DOCLING_OCR_DET_ONNX/REC_ONNX/DICT/TEXTLINE_ORI_ONNX` | 未设置 | `docling-ml` 单模型文件覆盖（优先于目录解析） |
| `OXR_BASE_URL` / `OXR_API_KEY` / `OXR_TIMEOUT` | 未设置 / `dummy` / `600` | OXR 文档解析 |
| `OPENDATALOADER_APISERVER` / `OPENDATALOADER_API_KEY` / `OPENDATALOADER_TIMEOUT` | 未设置 / 未设置 / `600` | OpenDataLoader |
| `MINERU_APISERVER` / `MINERU_BACKEND` / `MINERU_SERVER_URL` | 未设置 / `pipeline` / 未设置 | MinerU |
| `MINERU_API_KEY` / `MINERU_DELETE_OUTPUT` / `MINERU_OUTPUT_DIR` | 未设置 / `1` / 未设置 | MinerU 凭据与输出控制 |
| `MINERU_REQUEST_TIMEOUT_SECONDS` / `MINERU_TIMEOUT_SECONDS` | `1800` / `30` | MinerU 超时 |
| `SOMARK_BASE_URL` / `SOMARK_API_KEY` | 未设置 | SoMark（仅 key 时用托管地址） |
| `SOMARK_IMAGE_FORMAT` / `SOMARK_FORMULA_FORMAT` / `SOMARK_TABLE_FORMAT` / `SOMARK_CS_FORMAT` | `url` / `latex` / `html` / `image` | SoMark 元素格式 |
| `SOMARK_ENABLE_INLINE_IMAGE` / `SOMARK_ENABLE_TABLE_IMAGE` / `SOMARK_ENABLE_IMAGE_UNDERSTANDING` | `1` / `1` / `1` | SoMark 功能开关 |
| `SOMARK_KEEP_HEADER_FOOTER` | `0` | 保留页眉页脚 |
| `SOMARK_ENABLE_TEXT_CROSS_PAGE` / `SOMARK_ENABLE_TABLE_CROSS_PAGE` / `SOMARK_ENABLE_TITLE_LEVEL_RECOGNITION` | `0` | SoMark 跨页与标题识别 |
| `SOMARK_SUBMIT_REQUEST_TIMEOUT_SECONDS` / `SOMARK_POLL_REQUEST_TIMEOUT_SECONDS` | `60` / `30` | SoMark 单请求超时 |
| `SOMARK_SUBMIT_BUDGET_SECONDS` / `SOMARK_POLL_BUDGET_SECONDS` | `600` / `600` | SoMark 总预算 |
| `MONKEYOCRV2_SERVER_URL` | 未设置 | MonkeyOCRv2 |
| `MISTRAL_OCR_API_KEY` / `MISTRAL_OCR_BASE_URL` / `MISTRAL_OCR_MODEL` | 未设置 / `https://api.mistral.ai/v1` / `mistral-ocr-latest` | Mistral OCR |
| `MISTRAL_OCR_TABLE_FORMAT` / `MISTRAL_OCR_KEEP_HEADER_FOOTER` | `html` / `0` | Mistral OCR 输出选项 |
| `RAYRAG_GS_BIN` / `RAYRAG_GS_CMAP_DIR` | 未设置（PATH 中 `gs`） | Ghostscript 可执行文件/CMap 目录 |
| `TAVILY_API_KEY` / `SERPAPI_API_KEY` / `BOCHA_API_KEY` | 未设置 | Canvas/Agent 工具凭据 |
| `JIN10_SECRET_KEY` / `QWEATHER_API_KEY` / `SEARXNG_URL` | 未设置 | 财经/天气/元搜索工具 |
| `TUSHARE_TOKEN` / `IWENCAI_HEXIN_V` | 未设置 | 行情工具凭据 |
| `BAIDU_TRANSLATE_APPID` / `BAIDU_TRANSLATE_KEY` | 未设置 | 百度翻译工具 |
| `TENCENT_REGION` | `ap-guangzhou` | 腾讯云文档解析区域 |
| `RAYRAG_ALLOW_PRIVATE_DB_HOSTS` | `0` | 允许数据库组件访问私网/回环地址 |
| `SAS_TOKEN` | 未设置 | Azure Blob 回退 SAS 令牌 |
| `RAYRAG_CHROMIUM_BIN` | `chromium` | 网页转 PDF 的 Chromium |
| `RAYRAG_STORAGE_ENDPOINT` / `RAYRAG_STORAGE_REGION` / `RAYRAG_STORAGE_ACCESS_KEY` / `RAYRAG_STORAGE_SECRET_KEY` / `RAYRAG_STORAGE_PATH_STYLE` | 未设置 / `us-east-1` / 未设置 / 未设置 / `true` | S3 兼容对象存储 |
| `RAYRAG_OAUTH_CONFIG` | 未设置 | OAuth 登录渠道 JSON |
| `RAYRAG_WHITELIST_FILE` / `REGISTER_ENABLED` / `DISABLE_PASSWORD_LOGIN` | 未设置 / `1` / `false` | 注册白名单/开关/仅 SSO |
| `RAYRAG_PASSWORD_PRIVATE_KEY_FILE` | 未设置 | RSA 密码传输私钥路径 |
| `RAYRAG_DISCORD_URL` / `RAYRAG_GITHUB_URL` / `RAYRAG_HELP_URL` | RAGFlow/项目默认 | 界面外链 |
| `RAYRAG_RES_PATH` / `RAGFLOW_RES_PATH` | 未设置 | 资源目录覆盖 |

### 聊天渠道

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAYRAG_CHANNELS_CONFIG` | 未设置 | 全部渠道 JSON 配置（`{"channels":{...}}`），优先于下列单项变量 |
| `RAYRAG_WEBHOOK_CALLBACK_URL` / `RAYRAG_WEBHOOK_TOKEN` | 未设置 | 通用 Webhook 出站回调地址与可选 Bearer token |
| `RAYRAG_FEISHU_APP_ID` / `RAYRAG_FEISHU_APP_SECRET` / `RAYRAG_FEISHU_DOMAIN` | 未设置 | 飞书渠道（app_id 与 app_secret 同时非空启用） |
| `RAYRAG_TELEGRAM_BOT_TOKEN` / `RAYRAG_TELEGRAM_BASE_URL` | 未设置 | Telegram 渠道（BASE_URL 默认 `https://api.telegram.org`） |
| `RAYRAG_DISCORD_BOT_TOKEN` / `RAYRAG_DISCORD_BASE_URL` | 未设置 | Discord 渠道（BASE_URL 默认 `https://discord.com/api/v10`） |
| `RAYRAG_DINGTALK_CLIENT_ID` / `RAYRAG_DINGTALK_CLIENT_SECRET` / `RAYRAG_DINGTALK_SESSION_WEBHOOK` / `RAYRAG_DINGTALK_SIGN_SECRET` | 未设置 | 钉钉渠道（client_id 与 client_secret 同时非空启用） |
| `RAYRAG_LINE_CHANNEL_SECRET` / `RAYRAG_LINE_CHANNEL_ACCESS_TOKEN` | 未设置 | LINE 渠道（两项同时非空启用） |
| `RAYRAG_QQBOT_APP_ID` / `RAYRAG_QQBOT_CLIENT_SECRET` / `RAYRAG_QQBOT_BASE_URL` | 未设置 | QQ Bot 渠道（BASE_URL 默认 `https://api.sgroup.qq.com`） |
| `RAYRAG_WECOM_CORP_ID` / `RAYRAG_WECOM_AGENT_ID` / `RAYRAG_WECOM_SECRET` / `RAYRAG_WECOM_TOKEN` / `RAYRAG_WECOM_AES_KEY` / `RAYRAG_WECOM_BOT_ID` | 未设置 | 企业微信渠道（webhook 模式五项齐全时优先；仅 bot_id + secret 用智能机器人 websocket 模式） |
| `RAYRAG_WHATSAPP_GATEWAY_BASE_URL` / `RAYRAG_WHATSAPP_GATEWAY_URL` / `RAYRAG_WHATSAPP_GATEWAY_TOKEN` | 未设置 / 未设置 / 未设置（网关地址默认 `http://127.0.0.1:3005`） | WhatsApp 外部网关地址（URL 为旧别名）与可选 Bearer token |
| `WHATSAPP_GATEWAY_COMMAND` / `WHATSAPP_GATEWAY_WORKDIR` / `WHATSAPP_GATEWAY_ENABLED` | 未设置 / `src/channels/whatsapp-gateway` / `true` | WhatsApp 外部网关进程命令行、工作目录与开关 |

### 构建与镜像

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RAYRAG_IMAGE` | `rayrag:local` | Compose 应用镜像 |
| `RAYRAG_FEATURES` | `postgres-backend,zvec-backend` | 编译特性列表 |
| `RAYRAG_MIRROR_PROFILE` | `auto` | `auto` / `cn` / `global` 构建镜像档位 |
| `POSTGRES_IMAGE` / `RUST_IMAGE` / `RUNTIME_IMAGE` | DaoCloud `postgres:18.7` / `rust:1.101.0-bookworm` / `debian:bookworm-slim` | 镜像覆盖 |
| `DEBIAN_MIRROR` / `DEBIAN_SECURITY_MIRROR` | 未设置 | APT 源覆盖 |
| `ZVEC_RELEASE_BASE` / `ZVEC_RELEASE_FALLBACK_BASE` / `ZVEC_DOWNLOAD_TIMEOUT` | Xget / GitHub / `900` | zvec native 库下载源与超时 |

## 构建与部署

### 纯 Linux

需要：**Rust 1.101+**、**PostgreSQL 18.7**、**zvec 0.9.0** 动态库、**Ghostscript**（PDF 页面渲染），视频解析需要 **ffmpeg/ffprobe**，网页转 PDF 需要 Chromium。

```bash
# 1) 构建（postgres-backend + zvec-backend 都是默认 feature）
export ZVEC_LIB_DIR="$HOME/.local/lib/zvec/0.9.0"   # 含 libzvec_c_api.so 与 TARGET
cargo build --release --locked

# 2) 配置并运行
export RAYRAG_POSTGRES_URL=postgresql://admin:admin@127.0.0.1:5432/rayrag
export RAYRAG_ZVEC_DIR=/var/lib/rayrag/zvec
./target/release/rayrag serve --port 9380
```

不预置管理员账户：首次在浏览器注册的账号自动成为管理员，其密码会同步到 PostgreSQL 管理员角色。不启用 zvec 时：`RAYRAG_FEATURES=postgres-backend` 重建，并设置 `RAYRAG_VECTOR_BACKEND=json`；请求 zvec 但二进制未编译该特性时启动失败，不会静默回退。

### 纯 Docker

```bash
cp .env.example .env   # 按需修改 RAYRAG_PORT / RAYRAG_POSTGRES_PASSWORD
docker compose --env-file .env up -d --build
```

- Compose 默认构建 PostgreSQL + zvec 双后端；应用镜像包含 `ghostscript`、`ffmpeg`、Chromium 与中文字体。
- 默认镜像：DaoCloud 的 `postgres:18.7`、`rust:1.101.0-bookworm` 与 `debian:bookworm-slim`，均可通过 `POSTGRES_IMAGE` / `RUST_IMAGE` / `RUNTIME_IMAGE` 覆盖。APT 默认走清华 TUNA 镜像；`RAYRAG_MIRROR_PROFILE=cn|global` 可强制档位。
- zvec 在 builder 阶段通过 Xget 下载对应架构预编译库，失败回退 GitHub；每个镜像下载受 `ZVEC_DOWNLOAD_TIMEOUT`（默认 900 秒）约束；运行镜像安装到 `/opt/zvec/lib`。
- 健康检查调用 `GET /api/v1/system/healthz`，实际访问 PostgreSQL snapshot worker 并检查 zvec 数据目录与已打开 collection；`GET /api/v1/system/status` 返回 doc engine、storage、database 与 task executor heartbeat 结构。
- 需要 JSON 向量索引时：`RAYRAG_FEATURES=postgres-backend`、`RAYRAG_VECTOR_BACKEND=json` 后重建。

### fnOS FPK

fnOS 可直接安装打包的 FPK（**x86_64 / aarch64**，默认端口 **9395**，被占用时自动顺延到下一个空闲端口）。数据与内置 PostgreSQL 位于所选卷的 `rayrag` share；运行目录的 `rayrag.env` 记录实际 `RAYRAG_PORT`，通常为 `/var/apps/rayrag/var/rayrag.env`。安装、升级、卸载与自行打包见 `fpk/README.md`。

- FPK 需要 `PATH` 中有 `ffmpeg` 与 Ghostscript（`gs`），用于视频描述与本地 PDF 页面渲染；可用 `RAYRAG_GS_BIN` 指定 `gs` 路径。
- x86_64 包包含按 x86-64-v2 基线与运行时 AVX2/AVX-512 分发的 zvec 库，并附带无 zvec 的 `rayrag-json` 后备二进制；aarch64 包通过 `RAYRAG_FPK_ARCH=aarch64` 构建，并使用对应架构的 PostgreSQL 与 zvec 预编译包。
- 无 AVX2 CPU 使用旧包时会自动选择 `rayrag-json`；也可用 `RAYRAG_FPK_FORCE_JSON=1` / `RAYRAG_FORCE_JSON=1` 强制 JSON 向量索引。
- 便携版 PostgreSQL 默认从阿里云 Maven 镜像下载；可用 `RAYRAG_FPK_PG_URL` / `RAYRAG_FPK_PG_ARCHIVE` 覆盖下载地址或使用本地缓存。

## 快速开始

```bash
# 纯 Linux
export ZVEC_LIB_DIR="$HOME/.local/lib/zvec/0.9.0"
cargo build --release --locked
./target/release/rayrag serve --port 9380

# 纯 Docker
cp .env.example .env
docker compose --env-file .env up -d --build
# 浏览器打开 http://<host>:9380（或 .env 中的 RAYRAG_PORT），注册首个账号即管理员
```

模型链路（LLM/embedding/rerank/OCR）通过环境变量或页面配置注入：`LLM_API_BASE` / `EMBED_API_BASE` / `RERANK_API_BASE` / `RAYRAG_OCR_BASE_URL`。

## 依赖

- [zvec-rust](https://github.com/zvec-ai/zvec-rust) — zvec 向量数据库 Rust 绑定（v0.9.0）
- [docling.rs](https://github.com/docling-project/docling.rs) 2.117.3 — Docling 的 Rust 移植（可选 `docling-ml` 完整 ML 流水线）
- [lopdf](https://crates.io/crates/lopdf) — PDF 解析与 DocGenerator 纯 Rust 生成
- [docx-rs](https://crates.io/crates/docx-rs) — DOCX 解析及生成结果回读验证
- [leiden-rs](https://crates.io/crates/leiden-rs) 0.8.1 — GraphRAG hierarchical Leiden 社区发现
