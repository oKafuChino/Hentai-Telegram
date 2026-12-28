#!/usr/bin/env bash
# Install a systemd path unit on the Linux host so /update inside Docker triggers update.sh safely.
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
REPO_DIR="$(pwd)"

[[ $(uname -s) == Linux ]] || { echo '仅支持 Linux VPS。' >&2; exit 1; }
command -v systemctl >/dev/null || { echo '未检测到 systemd，无法安装宿主机自动更新监听器。' >&2; exit 1; }
[[ -f "$REPO_DIR/.env" ]] || { echo '未找到 .env，请先运行 bash install.sh。' >&2; exit 1; }

if [[ $EUID == 0 ]]; then SUDO=(); else SUDO=(sudo); command -v sudo >/dev/null; fi

read -r APP_UID APP_GID < <(python3 "$REPO_DIR/scripts/configure.py" ids)
"${SUDO[@]}" install -d -m 750 -o "$APP_UID" -g "$APP_GID" "$REPO_DIR/data" "$REPO_DIR/data/app"
"${SUDO[@]}" chmod +x "$REPO_DIR/scripts/host_update_runner.sh"

SERVICE_FILE="/etc/systemd/system/hentai-telegram-updater.service"
PATH_FILE="/etc/systemd/system/hentai-telegram-updater.path"

ESCAPED_REPO_DIR="${REPO_DIR//\\/\\\\}"
ESCAPED_REPO_DIR="${ESCAPED_REPO_DIR//%/%%}"
ESCAPED_REPO_DIR="${ESCAPED_REPO_DIR//$/$$}"
QUOTED_RUNNER="/usr/bin/bash \"${ESCAPED_REPO_DIR//\"/\\\"}/scripts/host_update_runner.sh\""

"${SUDO[@]}" tee "$SERVICE_FILE" >/dev/null <<EOF
[Unit]
Description=Hentai-Telegram Host Updater
After=docker.service

[Service]
Type=oneshot
TimeoutStartSec=1320
WorkingDirectory=$ESCAPED_REPO_DIR
ExecStart=$QUOTED_RUNNER
EOF

"${SUDO[@]}" tee "$PATH_FILE" >/dev/null <<EOF
[Unit]
Description=Watch Hentai-Telegram update request from container

[Path]
PathExists=$ESCAPED_REPO_DIR/data/app/update.request

[Install]
WantedBy=multi-user.target
EOF

"${SUDO[@]}" python3 - "$REPO_DIR/data/app/.host_updater_ready" "$APP_UID" "$APP_GID" <<'PY'
import os, sys, tempfile
from pathlib import Path

target = Path(sys.argv[1])
uid, gid = int(sys.argv[2]), int(sys.argv[3])
fd, tmp = tempfile.mkstemp(prefix=".ready.", dir=target.parent)
try:
    os.fchmod(fd, 0o644)
    os.fchown(fd, uid, gid)
    os.close(fd)
    os.replace(tmp, target)
except BaseException:
    try:
        os.unlink(tmp)
    except OSError:
        pass
    raise
PY

"${SUDO[@]}" systemctl daemon-reload
"${SUDO[@]}" systemctl enable --now hentai-telegram-updater.path

if grep -qE '^[[:space:]]*UPDATE_COMMAND=[^[:space:]"'"'"']|^[[:space:]]*UPDATE_COMMAND=("[^"]+"|'"'"'[^'"'"']+'"'"')' "$REPO_DIR/.env"; then
  echo '⚠️ 检测到 .env 中仍配置了 UPDATE_COMMAND，在 Docker 容器模式下建议删除该行以启用宿主机监听更新。'
fi

echo '✅ 已安装并启用宿主机自动更新服务 (hentai-telegram-updater.path)！'
echo '现在可以在 Telegram 中直接发送 /update 自动更新并重启容器。'
