# Hentai-Telegram Rust 附属节点 Agent (`agent-rs`)

专为低配 VPS / 小内存容器（64–128 MB RAM）设计的超轻量 Rust 下载节点，完全兼容 Master 的 `/api/worker/v1/*` Pull 协议，**严格约束每个节点同时仅下载 1 本漫画**。

## 为何占用极低

- **单线程 Tokio 运行时**（`current_thread`）：避免多线程栈内存开销，空闲常驻内存显著低于 Python + Pillow + aiohttp + boto3。
- **纯 Rust + Rustls**：无 OpenSSL/Python 解释器依赖，支持 `opt-level = "z"` + full LTO + `strip` 编译为单一静态二进制。
- **逐页流式落盘 + 即时清理**：图片流式写入临时目录，逐张解码/缩放/切片/上传后立即 `unlink`，避免整本图片驻留内存。
- **零永久存储凭据**：通过 Master 签发的 R2/S3 预签名 `PUT` URL 直传图片（未配置 S3 时回退 Catbox）。

## 支持的图源

| 图源 | 实现方式 | 说明 |
|---|---|---|
| `nhentai` | 原生 Rust（API v2 + CDN 校验） | 零 Python 依赖，支持 `NHENTAI_API_KEY` |
| `ehentai` | 原生 Rust（HTML 解析 + 分页 + `nl=` 重载） | 零 Python 依赖 |
| `exhentai` | 原生 Rust（复用 EH + Cookie 校验） | 需配置 `EXHENTAI_COOKIE` |
| `jmcomic` | 可选外部命令桥接（`PROVIDER_COMMAND`） | 仅在显式配置 `PROVIDER_COMMAND` 时按 `docs/PROVIDER_PROTOCOL.md` 调用子进程 |

## 构建与运行

### Docker 构建（推荐）

```bash
cd agent-rs
docker build -t hentai-telegram-agent:rs .

docker run -d --name manga-worker-1 --restart unless-stopped \
  --memory=128m --memory-swap=128m \
  -v /path/to/worker-cache:/storage \
  -e MASTER_URL="https://你的Master公网域名" \
  -e WORKER_TOKEN="从管理面板节点状态生成的令牌" \
  -e WORKER_SOURCES="exhentai,ehentai,nhentai" \
  -e EXHENTAI_COOKIE="ipb_member_id=...; ipb_pass_hash=...; igneous=..." \
  hentai-telegram-agent:rs
```

### 本地 Cargo 构建

```bash
cd agent-rs
# 默认纯 Rust（图片编码输出 JPEG，兼容性与体积最佳，无 C 依赖）
cargo build --release

# 如需启用 libwebp 有损 WebP 编码（需系统安装 libwebp-dev 与 C 工具链）
cargo build --release --features webp-lossy
```

### 单元测试

```bash
cd agent-rs
cargo test
```

## 环境变量

| 变量 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `MASTER_URL` | 是 | - | Master 节点的 HTTP/HTTPS 地址（如 `https://panel.example.com`） |
| `WORKER_TOKEN` | 是 | - | Master 管理面板生成的节点令牌（仅需 Bearer Token） |
| `WORKER_SOURCES` | 否 | `ehentai,exhentai,nhentai` | 本节点允许领取的图源（逗号分隔，支持 `eh`/`ex`/`nh`/`jm` 简写） |
| `EXHENTAI_COOKIE` | 按需 | - | 启用 `exhentai` 时必填（含 `ipb_member_id`、`ipb_pass_hash`、`igneous`） |
| `NHENTAI_API_KEY` | 否 | - | 可选 nHentai API Key |
| `PROVIDER_COMMAND` | 否 | - | 可选外部图源命令（启用 `jmcomic` 时使用） |
| `STORAGE_ROOT` | 否 | `./data/worker-storage` | 本地临时缓存目录 |
| `DOWNLOAD_CONCURRENCY` | 否 | `2` | 本书内部的并发下载页数（1–16，小内存推荐 `1`–`2`） |
| `OPERATION_TIMEOUT` | 否 | `180` | 单次 HTTP 请求超时秒数 |
| `NODE_HEARTBEAT_INTERVAL` | 否 | `20` | 心跳与租约续期周期（秒） |
| `WORKER_POLL_INTERVAL` | 否 | `3` | 空闲轮询间隔（秒） |
| `DISK_SPACE_CHECK_ENABLED` | 否 | `false` | 是否启用本地磁盘剩余空间检查 |
| `MIN_FREE_SPACE_GB` | 否 | `2` | 磁盘检查阈值（GiB） |
