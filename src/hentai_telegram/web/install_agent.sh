#!/bin/sh
set -eu

# Hentai-Telegram Rust Agent one-click installer (1 book/node, low-memory).
# Secrets are written to a chmod-600 env file instead of process arguments.

MASTER_URL="${MASTER_URL:-}"
WORKER_TOKEN="${WORKER_TOKEN:-}"
WORKER_SOURCES="${WORKER_SOURCES:-ehentai,exhentai,nhentai}"
EXHENTAI_COOKIE="${EXHENTAI_COOKIE:-}"
NHENTAI_API_KEY="${NHENTAI_API_KEY:-}"
CACHE_DIR="${CACHE_DIR:-/var/lib/hentai-telegram-agent}"
REPO_URL="${REPO_URL:-https://github.com/oKafuChino/Hentai-Telegram.git}"
REPO_BRANCH="${REPO_BRANCH:-main}"
IMAGE_NAME="${IMAGE_NAME:-hentai-telegram-agent:rs}"
BIN_URL="${BIN_URL:-}"
INSTALL_MODE="${INSTALL_MODE:-auto}"
DOWNLOAD_CONCURRENCY="${DOWNLOAD_CONCURRENCY:-2}"
CONTAINER_NAME="hentai-telegram-agent"
SERVICE_NAME="hentai-telegram-agent"

usage() {
  cat <<'EOF'
用法:
  curl -fsSL "https://<MASTER>/worker/install.sh" | sh -s -- \
    --master "https://<MASTER>" \
    --token "<WORKER_TOKEN>" \
    [--sources "ehentai,exhentai,nhentai"] \
    [--mode auto|docker|binary] \
    [--ex-cookie "..."] \
    [--nh-key "..."] \
    [--concurrency 2] \
    [--cache-dir /var/lib/hentai-telegram-agent] \
    [--image hentai-telegram-agent:rs] \
    [--bin-url https://.../hentai-telegram-agent] \
    [--repo https://github.com/oKafuChino/Hentai-Telegram.git] \
    [--branch main]
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --master) MASTER_URL="${2:-}"; shift 2 ;;
    --token) WORKER_TOKEN="${2:-}"; shift 2 ;;
    --sources) WORKER_SOURCES="${2:-}"; shift 2 ;;
    --ex-cookie) EXHENTAI_COOKIE="${2:-}"; shift 2 ;;
    --nh-key) NHENTAI_API_KEY="${2:-}"; shift 2 ;;
    --cache-dir) CACHE_DIR="${2:-}"; shift 2 ;;
    --repo) REPO_URL="${2:-}"; shift 2 ;;
    --branch) REPO_BRANCH="${2:-}"; shift 2 ;;
    --image) IMAGE_NAME="${2:-}"; shift 2 ;;
    --bin-url) BIN_URL="${2:-}"; shift 2 ;;
    --mode) INSTALL_MODE="${2:-}"; shift 2 ;;
    --concurrency) DOWNLOAD_CONCURRENCY="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "未知参数: $1" >&2; usage; exit 2 ;;
  esac
done

case "$MASTER_URL" in
  http://*|https://*) ;;
  *) echo "错误: --master 必须是 http:// 或 https:// 地址" >&2; exit 2 ;;
esac

MASTER_URL="${MASTER_URL%/}"

if [ -z "$WORKER_TOKEN" ]; then
  echo "错误: 缺少 --token" >&2
  exit 2
fi

case "$WORKER_TOKEN" in
  *" "*|*"	"*|*"
"*) echo "错误: --token 不能包含空白字符" >&2; exit 2 ;;
esac

case "$INSTALL_MODE" in
  auto|docker|binary) ;;
  *) echo "错误: --mode 必须是 auto、docker 或 binary" >&2; exit 2 ;;
esac

case "$DOWNLOAD_CONCURRENCY" in
  ''|*[!0-9]*) echo "错误: --concurrency 必须是正整数" >&2; exit 2 ;;
esac

if [ "$(id -u)" -eq 0 ]; then
  CONFIG_DIR="/etc/hentai-telegram-agent"
  BIN_PATH="/usr/local/bin/hentai-telegram-agent"
else
  CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hentai-telegram-agent"
  BIN_PATH="$HOME/.local/bin/hentai-telegram-agent"
  if [ "$CACHE_DIR" = "/var/lib/hentai-telegram-agent" ]; then
    CACHE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/hentai-telegram-agent"
  fi
fi

ENV_FILE="$CONFIG_DIR/agent.env"
mkdir -p "$CONFIG_DIR" "$CACHE_DIR"
chmod 700 "$CONFIG_DIR"

OLD_UMASK="$(umask)"
umask 077
cat > "$ENV_FILE" <<EOF
MASTER_URL=$MASTER_URL
WORKER_TOKEN=$WORKER_TOKEN
WORKER_SOURCES=$WORKER_SOURCES
STORAGE_ROOT=/storage
DOWNLOAD_CONCURRENCY=$DOWNLOAD_CONCURRENCY
WORKER_POLL_INTERVAL=3
NODE_HEARTBEAT_INTERVAL=20
EXHENTAI_COOKIE=$EXHENTAI_COOKIE
NHENTAI_API_KEY=$NHENTAI_API_KEY
EOF
umask "$OLD_UMASK"
chmod 600 "$ENV_FILE"

MODE="$INSTALL_MODE"
if [ "$MODE" = "auto" ]; then
  if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
    MODE="docker"
  else
    MODE="binary"
  fi
fi

if [ "$MODE" = "docker" ]; then
  echo "[1/3] 检测到 Docker，使用容器模式部署 Rust Agent..."
  if [ "$IMAGE_NAME" = "hentai-telegram-agent:rs" ] && ! docker image inspect "$IMAGE_NAME" >/dev/null 2>&1; then
    if ! command -v git >/dev/null 2>&1; then
      echo "错误: 需要安装 git 以构建 $IMAGE_NAME，或通过 --image 指定已有镜像" >&2
      exit 1
    fi
    TMP_BUILD="$(mktemp -d)"
    trap 'rm -rf "$TMP_BUILD"' EXIT
    echo "[2/3] 正在拉取 agent-rs 源码并构建轻量镜像..."
    git clone --depth 1 --branch "$REPO_BRANCH" "$REPO_URL" "$TMP_BUILD/repo"
    docker build -t "$IMAGE_NAME" "$TMP_BUILD/repo/agent-rs"
  else
    echo "[2/3] 使用镜像: $IMAGE_NAME"
  fi

  docker rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
  echo "[3/3] 启动容器 $CONTAINER_NAME (内存上限 128MB)..."
  docker run -d \
    --name "$CONTAINER_NAME" \
    --restart unless-stopped \
    --memory=128m --memory-swap=128m \
    --env-file "$ENV_FILE" \
    -v "$CACHE_DIR:/storage" \
    "$IMAGE_NAME" >/dev/null

  echo "✅ 安装完成！查看日志: docker logs -f $CONTAINER_NAME"
  exit 0
fi

echo "[1/3] 使用二进制模式部署 Rust Agent..."
# Rewrite STORAGE_ROOT to actual host path for binary mode
sed "s|^STORAGE_ROOT=.*|STORAGE_ROOT=$CACHE_DIR|" "$ENV_FILE" > "$ENV_FILE.tmp" && mv "$ENV_FILE.tmp" "$ENV_FILE"
chmod 600 "$ENV_FILE"
mkdir -p "$(dirname "$BIN_PATH")"

if [ -n "$BIN_URL" ]; then
  echo "[2/3] 正在下载预编译二进制..."
  curl -fsSL "$BIN_URL" -o "$BIN_PATH"
  chmod +x "$BIN_PATH"
elif command -v cargo >/dev/null 2>&1 && command -v git >/dev/null 2>&1; then
  TMP_BUILD="$(mktemp -d)"
  trap 'rm -rf "$TMP_BUILD"' EXIT
  echo "[2/3] 正在拉取源码并通过 cargo 编译 release 版本..."
  git clone --depth 1 --branch "$REPO_BRANCH" "$REPO_URL" "$TMP_BUILD/repo"
  (cd "$TMP_BUILD/repo/agent-rs" && cargo build --release)
  cp "$TMP_BUILD/repo/agent-rs/target/release/hentai-telegram-agent" "$BIN_PATH"
  chmod +x "$BIN_PATH"
else
  echo "错误: 未检测到可用 Docker，且缺少 --bin-url 或 (git + cargo)。请安装 Docker 后重试，或传入 --bin-url。" >&2
  exit 1
fi

if [ "$(id -u)" -eq 0 ] && command -v systemctl >/dev/null 2>&1; then
  echo "[3/3] 配置并启动 systemd 服务 $SERVICE_NAME..."
  cat > "/etc/systemd/system/$SERVICE_NAME.service" <<EOF
[Unit]
Description=Hentai-Telegram Rust Worker Agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=$ENV_FILE
ExecStart=$BIN_PATH
Restart=always
RestartSec=5
MemoryMax=128M

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable --now "$SERVICE_NAME"
  echo "✅ 安装完成！查看日志: journalctl -u $SERVICE_NAME -f"
else
  echo "[3/3] 二进制已安装至 $BIN_PATH，配置文件位于 $ENV_FILE"
  echo "启动命令: set -a && . \"$ENV_FILE\" && set +a && \"$BIN_PATH\""
fi
