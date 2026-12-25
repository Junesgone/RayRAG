# 国内直连模型端点推荐（中国大陆网络适配）

RayRAG 的模型接入统一走 OpenAI 兼容协议：

- **LLM / 视觉**：配置里 `model@instance@provider`（也支持省略实例的 `model@provider`；如 `Qwen/Qwen2.5-VL-7B-Instruct@default@SILICONFLOW`）；`GET /v1/models` 会返回租户的对话模型选择器。内置 RAGFlow 兼容的模型目录（73 家提供商、1009 条模型记录，按模型名去重后 1008 个；类型标签 `t`：chat / embedding / rerank / image2text（视觉）/ tts / speech2text（ASR）/ ocr）；`Model providers` 页面内置 71 张可直接添加的提供商卡片（含本机 Ollama / vLLM / LM Studio / llama.cpp 等运行时，以及 OCR / ASR / TTS 服务）。
- **Embedding**：环境变量 `EMBED_API_BASE` + `EMBED_API_KEY` + `EMBED_MODEL`（OpenAI 兼容 `/embeddings`），或在页面设置默认向量模型；`POST /v1/embeddings` 省略 `model` 时使用该默认模型。
- **Rerank**：环境变量 `RERANK_API_BASE` + `RERANK_API_KEY` + `RERANK_MODEL`（OpenAI 兼容 `/rerank`），或在页面设置默认重排模型；`POST /v1/rerank` 支持 `query`、`documents` 与可选 `top_n`。
- **语音（TTS / ASR）与 OCR**：TTS/ASR 由模型工厂按提供商协议创建：TTS 支持 Fish Audio、Qwen/DashScope、智谱与 OpenAI 兼容 `/audio/speech`（StepFun、SiliconFlow、GPUStack、Xinference、Ollama 变体）；ASR 支持 GreenPT、Qwen/DashScope（含 Fun-ASR）、智谱、腾讯云及 OpenAI 兼容 `/audio/transcriptions`（GPUStack、Xinference、FunASR 等变体）；通用 `RAYRAG_TTS_*` / `RAYRAG_ASR_*` 仍可指向自定义 OpenAI 兼容端点。OCR 类型目录条目（MinerU、PaddleOCR、OpenDataLoader、SoMark、Mistral OCR）复用对应解析客户端，需配置解析器地址/密钥（见 README「OCR 与 PDF 版面后端」），不通过通用对话模型调用。
- **本机 GPU 端点**：推荐先用本机 OpenAI 兼容服务，例如：
  - LLM/视觉：`http://127.0.0.1:8000/v1`（vLLM）或 `http://127.0.0.1:11434`（Ollama）
  - Embedding：本机向量服务或同一兼容服务的 `/v1/embeddings`（例如 `http://127.0.0.1:8001/v1`）
  - Rerank：本机重排服务的 `/rerank`（例如 `http://127.0.0.1:8002/v1`，服务须支持重排协议）
  - Docker 内访问宿主机服务请使用宿主机局域网 IP 或 `host.docker.internal`，不要写 `127.0.0.1`。

---

## 一、Embedding 推荐（EMBED_API_BASE / EMBED_MODEL）

| 提供商 | OpenAI 兼容端点 | 推荐模型 | 备注 |
|---|---|---|---|
| 硅基流动 SILICONFLOW | `https://api.siliconflow.cn/v1` | `BAAI/bge-m3`、`Qwen/Qwen3-Embedding-4B`、`Qwen/Qwen3-Embedding-8B` | 免费额度友好，中文效果稳定 |
| 通义 Tongyi-Qianwen | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `text-embedding-v3`、`text-embedding-v4` | 阿里云百炼兼容模式 |
| 智谱 ZHIPU-AI | `https://open.bigmodel.cn/api/paas/v4` | `embedding-3` | |
| GiteeAI | `https://ai.gitee.com/v1/` | `Qwen3-Embedding-4B`、`bce-embedding-base_v1` | |
| 302.AI | 见官网（聚合器） | `jina-clip-v2` | 聚合多家 |
| Jiekou.AI | 见官网（聚合器） | `baai/bge-m3` | 聚合多家 |

## 二、Rerank 推荐（RERANK_API_BASE / RERANK_MODEL）

| 提供商 | 端点 | 推荐模型 |
|---|---|---|
| 硅基流动 | `https://api.siliconflow.cn/v1` | `BAAI/bge-reranker-v2-m3`、`netease-youdao/bce-reranker-base_v1` |
| 通义 | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `gte-rerank-v2`、`qwen3-rerank` |
| GiteeAI | `https://ai.gitee.com/v1/` | `Qwen3-Reranker-4B`、`bge-reranker-v2-m3` |
| Jiekou.AI | 见官网 | `baai/bge-reranker-v2-m3` |

## 三、视觉 / 多模态推荐（LLM 工厂 image2text 类型）

| 提供商 | 端点 | 推荐模型 |
|---|---|---|
| 硅基流动 | `https://api.siliconflow.cn/v1` | `Qwen/Qwen2.5-VL-72B-Instruct`、`Qwen/QVQ-72B-Preview` |
| 通义 | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `qwen3-vl-plus`、`qwen-vl-max` |
| 智谱 | `https://open.bigmodel.cn/api/paas/v4` | `glm-4.5v` |
| GiteeAI | `https://ai.gitee.com/v1/` | `Qwen2.5-VL-32B-Instruct`、`ERNIE-4.5-Turbo-VL` |
| 月之暗面 Moonshot | `https://api.moonshot.cn/v1` | `moonshot-v1-128k-vision-preview` |

## 四、Chat / 推理推荐（LLM 工厂 chat 类型，国内直连）

- **DeepSeek**：`https://api.deepseek.com/v1`（`deepseek-flash` / `deepseek-v4-flash` / `deepseek-v4-pro`；兼容 `deepseek-chat` / `deepseek-reasoner`；`deepseek-flash` 支持内置联网搜索、读链接、安全校验与图片输入）；原生 Anthropic Messages API 使用 `https://api.deepseek.com/anthropic`，OpenAI Responses API 使用完整端点 `https://api.deepseek.com/responses`。
- **硅基流动**：`Qwen/Qwen3-...`、`deepseek-ai/DeepSeek-V3` 等 71 个模型。
- **通义**：`qwen3-*` 系列 132 个模型。
- **智谱**：`glm-4.5` 等 25 个模型。
- **月之暗面**：`kimi-*` 等 18 个模型。
- **MiniMax**：`https://api.minimaxi.com/v1`（国内版用 `https://api.minimax.chat/v1`）。

## 五、外网工具的国内替代

搜索与数据连接器可在知识库数据源（40 种来源，含 WebDAV、S3、Notion、语雀、飞书、GitLab、GitHub、邮箱、文档库等）以及 Agent Canvas 工具中使用；以下为面向大陆直连的搜索/工具替代：

| 外网工具 | RayRAG 国内直连替代 |
|---|---|
| Wikipedia | `baike`（百度百科） |
| Google / Google Scholar | `baidu` / `bing` / `bocha` / `baidu_scholar` |
| YahooFinance | `eastmoney` / `tencent_finance` / `jin10` |
| akshare / tushare | `akshare`（东财新闻）/ `tushare`（快讯） |
| DeepL | `translate`（百度翻译） |
| Tavily / SearXNG | `searxng`（自托管）+ `bing` / `bocha` |
| crawl4ai | `crawler`（SSRF 防护 + html/markdown/content） |

> 百度系对自动化请求偶发返回“安全验证”风控页，连接器会返回明确错误供上层重试或切换提供商；`BOCHA_API_KEY`、`JIN10_SECRET_KEY`、`QWEATHER_API_KEY` 等可选凭据见 `.env.example`。
