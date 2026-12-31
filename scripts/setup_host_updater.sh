#!/usr/bin/env bash
# Install a systemd path unit on the Linux host so /update inside Docker triggers update.sh safely.
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
REPO_DIR="$(pwd)"
if [[ "$REPO_DIR" == *$'\n'* || "$REPO_DIR" == *$'\r'* ]]; then
  echo '项目路径包含非法换行符，无法写入 systemd 配置。' >&2
  exit 1
fi
for dir_path in "$REPO_DIR/data" "$REPO_DIR/data/app"; do
  if [[ -L "$dir_path" ]]; then
    echo "Refusing symlink directory: $dir_path" >&2
    exit 1
  fi
done

[[ $(uname -s) == Linux ]] || { echo '仅支持 Linux VPS。' >&2; exit 1; }
command -v systemctl >/dev/null || { echo '未检测到 systemd，无法安装宿主机自动更新监听器。' >&2; exit 1; }
[[ -f "$REPO_DIR/.env" ]] || { echo '未找到 .env，请先运行 bash install.sh。' >&2; exit 1; }

if [[ $EUID == 0 ]]; then SUDO=(); else SUDO=(sudo); command -v sudo >/dev/null; fi

read -r APP_UID APP_GID < <(python3 "$REPO_DIR/scripts/configure.py" ids)
"${SUDO[@]}" install -d -m 750 -o "$APP_UID" -g "$APP_GID" "$REPO_DIR/data" "$REPO_DIR/data/app"
"${SUDO[@]}" chmod +x "$REPO_DIR/scripts/host_update_runner.sh"

SERVICE_FILE="/etc/systemd/system/hentai-telegram-updater.service"
PATH_FILE="/etc/systemd/system/hentai-telegram-updater.path"

ESCAPED_UNIT_DIR="${REPO_DIR//\\/\\\\}"
ESCAPED_UNIT_DIR="${ESCAPED_UNIT_DIR//%/%%}"
ESCAPED_EXEC_DIR="${ESCAPED_UNIT_DIR//$/'$$'}"
QUOTED_RUNNER="/usr/bin/bash \"${ESCAPED_EXEC_DIR//\"/\\\"}/scripts/host_update_runner.sh\""

"${SUDO[@]}" tee "$SERVICE_FILE" >/dev/null <<EOF
[Unit]
Description=Hentai-Telegram Host Updater
After=docker.service

[Service]
Type=oneshot
TimeoutStartSec=1320
WorkingDirectory=$ESCAPED_UNIT_DIR
ExecStart=$QUOTED_RUNNER
EOF

"${SUDO[@]}" tee "$PATH_FILE" >/dev/null <<EOF
[Unit]
Description=Watch Hentai-Telegram update request from container

[Path]
PathExists=$ESCAPED_UNIT_DIR/data/app/update.request

[Install]
WantedBy=multi-user.target
EOF

"${SUDO[@]}" python3 - "$REPO_DIR/data/app/.host_updater_ready" "$APP_UID" "$APP_GID" <<'PY'
import os, secrets, sys
from pathlib import Path

target = Path(sys.argv[1])
uid, gid = int(sys.argv[2]), int(sys.argv[3])
dir_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
dfd = os.open(target.parent, dir_flags)
tmp_name = f".ready.{secrets.token_hex(8)}"
try:
    open_flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp_name, open_flags, 0o644, dir_fd=dfd)
    try:
        os.fchmod(fd, 0o644)
        os.fchown(fd, uid, gid)
    finally:
        os.close(fd)
    os.replace(tmp_name, target.name, src_dir_fd=dfd, dst_dir_fd=dfd)
except BaseException:
    try:
        os.unlink(tmp_name, dir_fd=dfd)
    except OSError:
        pass
    raise
finally:
    os.close(dfd)
PY

"${SUDO[@]}" systemctl daemon-reload
"${SUDO[@]}" systemctl enable --now hentai-telegram-updater.path

if grep -qE '^[[:space:]]*UPDATE_COMMAND=[^[:space:]"'"'"']|^[[:space:]]*UPDATE_COMMAND=("[^"]+"|'"'"'[^'"'"']+'"'"')' "$REPO_DIR/.env"; then
  echo '⚠️ 检测到 .env 中仍配置了 UPDATE_COMMAND，在 Docker 容器模式下建议删除该行以启用宿主机监听更新。'
fi

echo '✅ 已安装并启用宿主机自动更新服务 (hentai-telegram-updater.path)！'
echo '现在可以在 Telegram 中直接发送 /update 自动更新并重启容器。'
