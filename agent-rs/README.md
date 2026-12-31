# Hentai-Telegram Rust 附属节点 Agent (`agent-rs`)

专为低配 VPS / 小内存环境（Ubuntu / Debian / Alpine，无需 Docker）设计的超轻量原生 Rust 下载节点，完全兼容 Master 的 `/api/worker/v1/*` Pull 协议，**严格约束每个节点同时仅执行 1 个任务单元（整本任务或实验性分片子任务）**。

## 为何占用极低

- **支持实验性分片并行下载**：当 Master 开启「任务分片并行下载」后，Agent 会自动上报 `supports_sharding: true` 并领取页级分片子任务；旧版 Agent 仍保持向后兼容，仅领取整本任务。

- **原生静态二进制，无需 Docker / Python**：基于 `musl` 静态编译，可直接运行在 **Ubuntu / Debian / Alpine**（`x86_64` / `aarch64`）。
- **单线程 Tokio 运行时**（`current_thread`）：避免多线程栈内存开销。
- **纯 Rust + Rustls**：无 OpenSSL 依赖，并启用 `opt-level = "z"` + full LTO + `strip`。
- **逐页流式落盘 + 即时清理**：图片流式写入临时目录，默认将原始图片直接流式传回宿主机（Master）完成解混淆、缩放、WebP 压缩与上传（`WORKER_COMPRESS_ON_MASTER=true`），附属节点零图像解码/编码开销；若宿主机显式设为 `false`，则退回节点本地纯 Rust 压缩。
- **零永久存储凭据**：传回宿主机压缩模式无需任何存储凭据；本地压缩模式通过 Master 签发的 R2/S3 预签名 `PUT` URL 直传（未配置 S3 时回退 Catbox）。

## 支持的图源

| 图源 | 实现方式 | 说明 |
|---|---|---|
| `nhentai` | 原生 Rust（API v2 + CDN 校验） | 零 Python 依赖，支持 `NHENTAI_API_KEY` |
| `ehentai` | 原生 Rust（HTML 解析 + 分页 + `nl=` 重载） | 零 Python 依赖 |
| `exhentai` | 原生 Rust（复用 EH + Cookie 校验） | 需配置 `EXHENTAI_COOKIE` |
| `jmcomic` | 原生 Rust（移动端 API + AES-256-ECB 解密 + 图片混淆还原） | 零 Python 依赖，支持 `JM_API_DOMAINS` 覆盖与动态域名发现；仍可通过 `PROVIDER_COMMAND` 显式覆盖为外部命令 |

## 一键安装（推荐，无需 Docker）

在 Master Mini App「节点状态」页创建节点后，直接复制生成的一键安装命令到附属节点运行即可：

```bash
curl -fsSL 'https://<Master域名>/worker/install.sh' | sh -s -- \
  --master 'https://<Master域名>' \
  --token '<WORKER_TOKEN>' \
  --sources 'jmcomic,ehentai,exhentai,nhentai'
```

安装脚本会自动完成：
1. 识别系统（**Ubuntu / Debian / Alpine**）与架构（`x86_64` / `aarch64`）。
2. 将配置与令牌写入权限为 `600` 的独立文件（默认 `/etc/hentai-telegram-agent/agent.env`）。
3. 优先从 `--bin-url` 或 GitHub Releases 下载预编译静态 `musl` 二进制（零编译、零内存峰值）；若暂无 Release 二进制，则自动通过 `apt-get` / `apk` 安装依赖并以单线程低内存模式编译（`CARGO_BUILD_JOBS=1`）。
4. 自动注册并启动系统服务：
   - **Ubuntu / Debian (`systemd`)**：`journalctl -u hentai-telegram-agent -f`
   - **Alpine (`OpenRC`)**：`tail -f /var/log/hentai-telegram-agent.log` / `rc-service hentai-telegram-agent status`

> 如需启用 `exhentai`，可在命令末尾追加 `--ex-cookie 'ipb_member_id=...; ipb_pass_hash=...; igneous=...'`。  
> 如需使用自定义预编译二进制，可在命令末尾追加 `--bin-url 'https://.../hentai-telegram-agent'`。

## 手动构建与测试

```bash
cd agent-rs
cargo test
cargo build --release

# 如需启用 libwebp 有损 WebP 编码（需系统安装 libwebp-dev 与 C 工具链）
cargo build --release --features webp-lossy
```

## 环境变量

| 变量 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `MASTER_URL` | 是 | - | Master 节点的 HTTP/HTTPS 地址 |
| `WORKER_TOKEN` | 是 | - | Master 管理面板生成的节点令牌 |
| `WORKER_SOURCES` | 否 | `jmcomic,ehentai,exhentai,nhentai` | 本节点允许领取的图源（支持 `eh`/`ex`/`nh`/`jm` 简写） |
| `JM_API_DOMAINS` | 否 | - | 可选 JMComic API 域名列表（逗号分隔；留空时使用内置域名与动态发现） |
| `EXHENTAI_COOKIE` | 按需 | - | 启用 `exhentai` 时必填 |
| `NHENTAI_API_KEY` | 否 | - | 可选 nHentai API Key |
| `PROVIDER_COMMAND` | 否 | - | 可选外部图源命令（设置后会覆盖 `jmcomic` 原生实现） |
| `STORAGE_ROOT` | 否 | `./data/worker-storage` | 本地临时缓存目录 |
| `DOWNLOAD_CONCURRENCY` | 否 | `2` | 本书内部的并发下载页数（1–16，小内存推荐 `1`–`2`） |
| `OPERATION_TIMEOUT` | 否 | `180` | 单次 HTTP 请求超时秒数 |
| `NODE_HEARTBEAT_INTERVAL` | 否 | `20` | 心跳与租约续期周期（秒） |
| `WORKER_POLL_INTERVAL` | 否 | `3` | 空闲轮询间隔（秒） |
| `DISK_SPACE_CHECK_ENABLED` | 否 | `false` | 是否启用本地磁盘剩余空间检查 |
| `MIN_FREE_SPACE_GB` | 否 | `2` | 磁盘检查阈值（GiB） |
