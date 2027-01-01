#!/bin/sh
set -eu

# Hentai-Telegram Rust Agent one-click native installer (Ubuntu / Debian / Alpine).
# No Docker required. Secrets are written to a chmod-600 env file.

MASTER_URL="${MASTER_URL:-}"
WORKER_TOKEN="${WORKER_TOKEN:-}"
WORKER_SOURCES="${WORKER_SOURCES:-jmcomic,ehentai,exhentai,nhentai}"
EXHENTAI_COOKIE="${EXHENTAI_COOKIE:-}"
NHENTAI_API_KEY="${NHENTAI_API_KEY:-}"
JM_API_DOMAINS="${JM_API_DOMAINS:-}"
CACHE_DIR="${CACHE_DIR:-/var/lib/hentai-telegram-agent}"
REPO_URL="${REPO_URL:-https://github.com/oKafuChino/Hentai-Telegram.git}"
REPO_BRANCH="${REPO_BRANCH:-main}"
REPO_SLUG="${REPO_SLUG:-oKafuChino/Hentai-Telegram}"
BIN_URL="${BIN_URL:-}"
BIN_SHA256="${BIN_SHA256:-}"
DOWNLOAD_CONCURRENCY="${DOWNLOAD_CONCURRENCY:-2}"
KEEP_BUILD_DEPS=0
ALLOW_UNVERIFIED=0
SERVICE_NAME="hentai-telegram-agent"
TMP_BUILD=""
TMP_BIN=""
TMP_ENV=""
INSTALLED_ALPINE_DEPS=""
INSTALLED_APT_DEPS=""
INSTALLED_RUSTUP=0
HAD_HOME_CARGO=0
HAD_HOME_RUSTUP=0
HAD_ROOT_CARGO=0
HAD_ROOT_RUSTUP=0
[ -e "$HOME/.cargo" ] && HAD_HOME_CARGO=1
[ -e "$HOME/.rustup" ] && HAD_HOME_RUSTUP=1
[ -e "/root/.cargo" ] && HAD_ROOT_CARGO=1
[ -e "/root/.rustup" ] && HAD_ROOT_RUSTUP=1

cleanup() {
  if [ -n "$TMP_ENV" ] && [ -f "$TMP_ENV" ]; then
    rm -f "$TMP_ENV"
  fi
  if [ -n "$TMP_BIN" ] && [ -f "$TMP_BIN" ]; then
    rm -f "$TMP_BIN"
  fi
  if [ -n "$TMP_BUILD" ] && [ -d "$TMP_BUILD" ]; then
    rm -rf "$TMP_BUILD"
  fi
  if [ "$KEEP_BUILD_DEPS" -eq 0 ] && [ "$(id -u)" -eq 0 ]; then
    if [ -n "$INSTALLED_ALPINE_DEPS" ] && command -v apk >/dev/null 2>&1; then
      # shellcheck disable=SC2086
      apk del $INSTALLED_ALPINE_DEPS >/dev/null 2>&1 || true
    fi
    if [ -n "$INSTALLED_APT_DEPS" ] && command -v apt-get >/dev/null 2>&1; then
      # shellcheck disable=SC2086
      apt-get purge -y $INSTALLED_APT_DEPS >/dev/null 2>&1 || true
      rm -rf /var/lib/apt/lists/*
    fi
    if [ "$INSTALLED_RUSTUP" -eq 1 ]; then
      [ "$HAD_HOME_CARGO" -eq 0 ] && rm -rf "$HOME/.cargo"
      [ "$HAD_HOME_RUSTUP" -eq 0 ] && rm -rf "$HOME/.rustup"
      [ "$HAD_ROOT_CARGO" -eq 0 ] && rm -rf /root/.cargo
      [ "$HAD_ROOT_RUSTUP" -eq 0 ] && rm -rf /root/.rustup
    fi
  fi
}
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
用法（支持 Ubuntu / Debian / Alpine，无需 Docker）:
  curl -fsSL "https://<MASTER>/worker/install.sh" | sh -s -- \
    --master "https://<MASTER>" \
    --token "<WORKER_TOKEN>" \
    [--sources "jmcomic,ehentai,exhentai,nhentai"] \
    [--jm-domains "domain1,domain2"] \
    [--ex-cookie "..."] \
    [--nh-key "..."] \
    [--concurrency 2] \
    [--cache-dir /var/lib/hentai-telegram-agent] \
    [--bin-url https://.../hentai-telegram-agent] \
    [--sha256 <64-hex-sha256>] \
    [--allow-unverified] \
    [--repo https://github.com/oKafuChino/Hentai-Telegram.git] \
    [--branch main]
EOF
}

require_value() {
  if [ "$#" -lt 2 ] || [ -z "${2:-}" ]; then
    echo "错误: 参数 $1 缺少取值" >&2
    usage
    exit 2
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --master) require_value "$1" "${2:-}"; MASTER_URL="$2"; shift 2 ;;
    --token) require_value "$1" "${2:-}"; WORKER_TOKEN="$2"; shift 2 ;;
    --sources) require_value "$1" "${2:-}"; WORKER_SOURCES="$2"; shift 2 ;;
    --jm-domains) require_value "$1" "${2:-}"; JM_API_DOMAINS="$2"; shift 2 ;;
    --ex-cookie) require_value "$1" "${2:-}"; EXHENTAI_COOKIE="$2"; shift 2 ;;
    --nh-key) require_value "$1" "${2:-}"; NHENTAI_API_KEY="$2"; shift 2 ;;
    --cache-dir) require_value "$1" "${2:-}"; CACHE_DIR="$2"; shift 2 ;;
    --repo) require_value "$1" "${2:-}"; REPO_URL="$2"; shift 2 ;;
    --branch) require_value "$1" "${2:-}"; REPO_BRANCH="$2"; shift 2 ;;
    --bin-url) require_value "$1" "${2:-}"; BIN_URL="$2"; shift 2 ;;
    --sha256) require_value "$1" "${2:-}"; BIN_SHA256="$2"; shift 2 ;;
    --concurrency) require_value "$1" "${2:-}"; DOWNLOAD_CONCURRENCY="$2"; shift 2 ;;
    --keep-build-deps) KEEP_BUILD_DEPS=1; shift ;;
    --allow-unverified) ALLOW_UNVERIFIED=1; shift ;;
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

reject_control_chars() {
  _name="$1"
  _val="$2"
  case "$_val" in
    *"
"*|*"$(printf '\r')"*)
      echo "错误: $_name 不能包含换行符" >&2
      exit 2
      ;;
  esac
}

reject_control_chars "--master" "$MASTER_URL"
reject_control_chars "--token" "$WORKER_TOKEN"
reject_control_chars "--sources" "$WORKER_SOURCES"
reject_control_chars "--jm-domains" "$JM_API_DOMAINS"
reject_control_chars "--ex-cookie" "$EXHENTAI_COOKIE"
reject_control_chars "--nh-key" "$NHENTAI_API_KEY"
reject_control_chars "--cache-dir" "$CACHE_DIR"
reject_control_chars "--repo" "$REPO_URL"
reject_control_chars "--branch" "$REPO_BRANCH"
reject_control_chars "--bin-url" "$BIN_URL"

if [ -n "$BIN_URL" ]; then
  case "$BIN_URL" in
    https://*) ;;
    *) echo "错误: --bin-url 必须是 https:// 地址" >&2; exit 2 ;;
  esac
fi

case "$REPO_URL" in
  https://*) ;;
  *) echo "错误: --repo 必须是 https:// 地址" >&2; exit 2 ;;
esac

case "$REPO_BRANCH" in
  ''|-*) echo "错误: --branch 不能以 '-' 开头或为空" >&2; exit 2 ;;
esac

case "$DOWNLOAD_CONCURRENCY" in
  ''|0|*[!0-9]*) echo "错误: --concurrency 必须是正整数" >&2; exit 2 ;;
esac

# Detect OS family (alpine / debian / ubuntu)
OS_FAMILY="unknown"
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID:-}" in
    alpine) OS_FAMILY="alpine" ;;
    ubuntu|debian) OS_FAMILY="debian" ;;
    *)
      case "${ID_LIKE:-}" in
        *debian*|*ubuntu*) OS_FAMILY="debian" ;;
        *alpine*) OS_FAMILY="alpine" ;;
      esac
      ;;
  esac
elif [ -f /etc/alpine-release ]; then
  OS_FAMILY="alpine"
elif [ -f /etc/debian_version ]; then
  OS_FAMILY="debian"
fi

# Detect CPU architecture
RAW_ARCH="$(uname -m)"
case "$RAW_ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) ARCH="$RAW_ARCH" ;;
esac

if [ "$(id -u)" -eq 0 ]; then
  CONFIG_DIR="/etc/hentai-telegram-agent"
  BIN_PATH="/usr/local/bin/hentai-telegram-agent"
  LOG_FILE="/var/log/hentai-telegram-agent.log"
else
  CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hentai-telegram-agent"
  BIN_PATH="$HOME/.local/bin/hentai-telegram-agent"
  LOG_FILE="$CONFIG_DIR/agent.log"
  if [ "$CACHE_DIR" = "/var/lib/hentai-telegram-agent" ]; then
    CACHE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/hentai-telegram-agent"
  fi
fi

ENV_FILE="$CONFIG_DIR/agent.env"
mkdir -p "$CONFIG_DIR" "$CACHE_DIR" "$(dirname "$BIN_PATH")"
chmod 700 "$CONFIG_DIR"

OLD_UMASK="$(umask)"
umask 077
TMP_ENV="$(mktemp "$CONFIG_DIR/.agent.env.XXXXXX")"
cat > "$TMP_ENV" <<EOF
MASTER_URL=$MASTER_URL
WORKER_TOKEN=$WORKER_TOKEN
WORKER_SOURCES=$WORKER_SOURCES
STORAGE_ROOT=$CACHE_DIR
DOWNLOAD_CONCURRENCY=$DOWNLOAD_CONCURRENCY
WORKER_POLL_INTERVAL=3
NODE_HEARTBEAT_INTERVAL=20
EXHENTAI_COOKIE=$EXHENTAI_COOKIE
NHENTAI_API_KEY=$NHENTAI_API_KEY
JM_API_DOMAINS=$JM_API_DOMAINS
EOF
chmod 600 "$TMP_ENV"
mv -f "$TMP_ENV" "$ENV_FILE"
TMP_ENV=""
umask "$OLD_UMASK"

echo "[1/3] 检测到系统: ${OS_FAMILY} (${ARCH})，正在准备原生 Rust Agent..."

install_deps_for_build() {
  if [ "$(id -u)" -ne 0 ]; then
    return 0
  fi
  if [ "$OS_FAMILY" = "alpine" ] && command -v apk >/dev/null 2>&1; then
    for pkg in git rust cargo gcc musl-dev pkgconfig; do
      if ! apk info -e "$pkg" >/dev/null 2>&1; then
        INSTALLED_ALPINE_DEPS="$INSTALLED_ALPINE_DEPS $pkg"
      fi
    done
    apk add --no-cache ca-certificates curl git rust cargo gcc musl-dev pkgconfig
  elif [ "$OS_FAMILY" = "debian" ] && command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    for pkg in git build-essential pkg-config; do
      if ! dpkg -s "$pkg" >/dev/null 2>&1; then
        INSTALLED_APT_DEPS="$INSTALLED_APT_DEPS $pkg"
      fi
    done
    apt-get install -y --no-install-recommends ca-certificates curl git build-essential pkg-config
    if ! command -v cargo >/dev/null 2>&1; then
      INSTALLED_RUSTUP=1
      curl --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 120 -fsSL -- https://sh.rustup.rs | sh -s -- -y --profile minimal
      if [ -f "$HOME/.cargo/env" ]; then
        # shellcheck disable=SC1091
        . "$HOME/.cargo/env"
      fi
    fi
  fi
}

verify_sha256() {
  file="$1"
  expected="$(printf '%s' "$2" | tr '[:upper:]' '[:lower:]')"
  case "$expected" in
    *[!0-9a-f]*|'') echo "错误: 无效的 SHA-256 校验值" >&2; return 1 ;;
  esac
  if [ "${#expected}" -ne 64 ]; then
    echo "错误: SHA-256 校验值长度必须为 64 位十六进制" >&2
    return 1
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  elif command -v openssl >/dev/null 2>&1; then
    actual="$(openssl dgst -sha256 "$file" | awk '{print $NF}')"
  else
    echo "错误: 缺少 sha256sum/openssl，无法校验二进制完整性" >&2
    return 1
  fi
  actual="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
  if [ "$actual" != "$expected" ]; then
    echo "错误: 二进制 SHA-256 校验失败 (期望 $expected, 实际 $actual)" >&2
    return 1
  fi
  return 0
}

download_binary() {
  url="$1"
  TMP_BIN="$(mktemp "$(dirname "$BIN_PATH")/.agent-bin.XXXXXX")"
  if curl --proto '=https' --tlsv1.2 --connect-timeout 15 --max-time 300 -fsSL -o "$TMP_BIN" -- "$url" && [ -s "$TMP_BIN" ]; then
    expected_sha="$BIN_SHA256"
    if [ -z "$expected_sha" ]; then
      fetched_sha="$(curl --proto '=https' --tlsv1.2 --connect-timeout 10 --max-time 30 -fsSL -- "${url}.sha256" 2>/dev/null | awk '{print $1; exit}' || true)"
      if [ -z "$fetched_sha" ]; then
        _url_clean="${url%%\?*}"
        _base_url="${_url_clean%/*}"
        _file_name="${_url_clean##*/}"
        fetched_sha="$(curl --proto '=https' --tlsv1.2 --connect-timeout 10 --max-time 30 -fsSL -- "${_base_url}/SHA256SUMS" 2>/dev/null | awk -v name="$_file_name" '$2 == name || $2 == ("*" name) {print $1; exit}' || true)"
      fi
      if [ -n "$fetched_sha" ]; then
        expected_sha="$fetched_sha"
      fi
    fi
    if [ -n "$expected_sha" ]; then
      if ! verify_sha256 "$TMP_BIN" "$expected_sha"; then
        rm -f "$TMP_BIN"
        TMP_BIN=""
        return 1
      fi
      echo "已通过 SHA-256 完整性校验。"
    elif [ "$ALLOW_UNVERIFIED" -eq 1 ]; then
      echo "警告: 未提供 --sha256 且远端未找到 .sha256 校验文件，因指定 --allow-unverified 跳过完整性校验。" >&2
    else
      echo "错误: 未提供 --sha256 且远端未找到 .sha256 校验文件，拒绝安装未校验的二进制（如需强制跳过请传入 --allow-unverified）。" >&2
      rm -f "$TMP_BIN"
      TMP_BIN=""
      return 1
    fi
    chmod 0755 "$TMP_BIN"
    mv -f "$TMP_BIN" "$BIN_PATH"
    TMP_BIN=""
    return 0
  fi
  rm -f "$TMP_BIN"
  TMP_BIN=""
  return 1
}

BINARY_READY=0

if [ -n "$BIN_URL" ]; then
  echo "[2/3] 正在从指定地址下载预编译二进制: $BIN_URL"
  if download_binary "$BIN_URL"; then
    BINARY_READY=1
  else
    echo "错误: 无法从 --bin-url 下载二进制: $BIN_URL" >&2
    exit 1
  fi
fi

if [ "$BINARY_READY" -eq 0 ] && { [ "$ARCH" = "x86_64" ] || [ "$ARCH" = "aarch64" ]; }; then
  DEFAULT_BIN_URL="https://github.com/${REPO_SLUG}/releases/latest/download/hentai-telegram-agent-linux-${ARCH}-musl"
  echo "[2/3] 尝试下载预编译静态二进制 (${ARCH}-musl)..."
  if download_binary "$DEFAULT_BIN_URL"; then
    BINARY_READY=1
  else
    echo "未找到预编译 Release 二进制，回退为本地源码编译..."
  fi
fi

if [ "$BINARY_READY" -eq 0 ]; then
  if [ -r /proc/meminfo ]; then
    MEM_KB="$(awk '/^MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)"
    SWAP_KB="$(awk '/^SwapTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)"
    TOTAL_MB="$(( (MEM_KB + SWAP_KB) / 1024 ))"
    if [ "$TOTAL_MB" -gt 0 ] && [ "$TOTAL_MB" -lt 768 ]; then
      echo "⚠️  警告: 当前可用总内存+Swap 仅约 ${TOTAL_MB}MB，本地编译 Rust 极易被 OOM (SIGKILL) 杀死。" >&2
      echo "   强烈建议先在 GitHub Actions 触发 rust-agent workflow 生成 musl 预编译二进制，" >&2
      echo "   打 v* 标签发布到 Releases 后直接重跑本命令，或使用 --bin-url 指定下载链接。" >&2
    fi
  fi
  if ! command -v cargo >/dev/null 2>&1 || ! command -v git >/dev/null 2>&1; then
    echo "[2/3] 正在安装编译依赖 (适配 ${OS_FAMILY})..."
    install_deps_for_build
  fi
  if ! command -v cargo >/dev/null 2>&1 || ! command -v git >/dev/null 2>&1; then
    echo "错误: 缺少 git 或 cargo，且无法自动安装。请手动安装后重试，或传入 --bin-url。" >&2
    exit 1
  fi
  TMP_BUILD="$(mktemp -d)"
  echo "[2/3] 正在拉取 agent-rs 源码并编译（单线程低内存模式）..."
  git clone --depth 1 --branch "$REPO_BRANCH" -- "$REPO_URL" "$TMP_BUILD/repo"
  (cd "$TMP_BUILD/repo/agent-rs" && CARGO_BUILD_JOBS=1 cargo build --release)
  TMP_BIN="$(mktemp "$(dirname "$BIN_PATH")/.agent-bin.XXXXXX")"
  cp "$TMP_BUILD/repo/agent-rs/target/release/hentai-telegram-agent" "$TMP_BIN"
  chmod 0755 "$TMP_BIN"
  mv -f "$TMP_BIN" "$BIN_PATH"
  TMP_BIN=""
  BINARY_READY=1
fi

# Remove any orphaned staging cache files from previous runs
if [ -n "$CACHE_DIR" ] && [ "$CACHE_DIR" != "/" ] && [ ! -L "$CACHE_DIR/staging" ]; then
  rm -rf "$CACHE_DIR/staging"
fi
mkdir -p "$CACHE_DIR/staging"

if [ -f "$BIN_PATH" ]; then
  BIN_SIZE="$(ls -lh "$BIN_PATH" | awk '{print $5}')"
  echo "[信息] Agent 二进制体积: $BIN_SIZE ($BIN_PATH)"
fi

# Safe launcher script: loads KEY=VALUE lines without shell-sourcing (. "$ENV_FILE"),
# so cookies containing ';' / spaces / '$()' cannot break parsing or execute commands.
RUN_WRAPPER="$CONFIG_DIR/run.sh"
cat > "$RUN_WRAPPER" <<'WRAP_EOF'
#!/bin/sh
set -eu
ENV_FILE="$1"
BIN_PATH="$2"
while IFS= read -r _line || [ -n "$_line" ]; do
  case "$_line" in
    ''|\#*) continue ;;
    *=*)
      _key="${_line%%=*}"
      _val="${_line#*=}"
      case "$_key" in
        [A-Za-z_][A-Za-z0-9_]*) export "$_key=$_val" ;;
      esac
      ;;
  esac
done < "$ENV_FILE"
exec "$BIN_PATH"
WRAP_EOF
chmod 0700 "$RUN_WRAPPER"

# Configure init service: systemd (Ubuntu/Debian) or OpenRC (Alpine)
if [ "$(id -u)" -eq 0 ] && command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
  echo "[3/3] 配置并启动 systemd 服务 ($SERVICE_NAME)..."
  cat > "/etc/systemd/system/$SERVICE_NAME.service" <<EOF
[Unit]
Description=Hentai-Telegram Rust Worker Agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/bin/sh "$RUN_WRAPPER" "$ENV_FILE" "$BIN_PATH"
Restart=always
RestartSec=5
MemoryMax=128M
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
CapabilityBoundingSet=
ReadWritePaths="$CACHE_DIR"

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable "$SERVICE_NAME"
  systemctl restart "$SERVICE_NAME"
  echo "✅ 安装完成！查看日志: journalctl -u $SERVICE_NAME -f"
elif [ "$(id -u)" -eq 0 ] && command -v rc-service >/dev/null 2>&1 && command -v rc-update >/dev/null 2>&1; then
  echo "[3/3] 配置并启动 Alpine OpenRC 服务 ($SERVICE_NAME)..."
  touch "$LOG_FILE"
  chmod 0600 "$LOG_FILE"
  cat > "/etc/init.d/$SERVICE_NAME" <<EOF
#!/sbin/openrc-run

name="hentai-telegram-agent"
description="Hentai-Telegram Rust Worker Agent"
command="/bin/sh"
command_args="'$RUN_WRAPPER' '$ENV_FILE' '$BIN_PATH'"
output_log="$LOG_FILE"
error_log="$LOG_FILE"
command_background=true
pidfile="/run/${SERVICE_NAME}.pid"

depend() {
    need net
    after firewall
}
EOF
  chmod +x "/etc/init.d/$SERVICE_NAME"
  rc-update add "$SERVICE_NAME" default >/dev/null 2>&1 || true
  rc-service "$SERVICE_NAME" restart
  echo "✅ 安装完成！查看日志: tail -f $LOG_FILE"
else
  echo "[3/3] 未检测到 systemd/OpenRC，以后台进程启动..."
  touch "$LOG_FILE"
  chmod 0600 "$LOG_FILE"
  nohup "$RUN_WRAPPER" "$ENV_FILE" "$BIN_PATH" >> "$LOG_FILE" 2>&1 &
  echo "✅ 安装完成！PID: $! | 查看日志: tail -f $LOG_FILE"
fi
