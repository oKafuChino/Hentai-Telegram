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
chmod +x "$REPO_DIR/scripts/host_update_runner.sh"

SERVICE_FILE="/etc/systemd/system/hentai-telegram-updater.service"
PATH_FILE="/etc/systemd/system/hentai-telegram-updater.path"

"${SUDO[@]}" tee "$SERVICE_FILE" >/dev/null <<EOF
[Unit]
Description=Hentai-Telegram Host Updater
After=docker.service

[Service]
Type=oneshot
WorkingDirectory=$REPO_DIR
ExecStart=/usr/bin/env bash $REPO_DIR/scripts/host_update_runner.sh
EOF

"${SUDO[@]}" tee "$PATH_FILE" >/dev/null <<EOF
[Unit]
Description=Watch Hentai-Telegram update request from container

[Path]
PathExists=$REPO_DIR/data/app/update.request

[Install]
WantedBy=multi-user.target
EOF

"${SUDO[@]}" touch "$REPO_DIR/data/app/.host_updater_ready"
"${SUDO[@]}" chmod 644 "$REPO_DIR/data/app/.host_updater_ready"
"${SUDO[@]}" chown "$APP_UID:$APP_GID" "$REPO_DIR/data/app/.host_updater_ready"

"${SUDO[@]}" systemctl daemon-reload
"${SUDO[@]}" systemctl enable --now hentai-telegram-updater.path

if grep -qE '^[[:space:]]*UPDATE_COMMAND=' "$REPO_DIR/.env"; then
  echo '⚠️ 检测到 .env 中仍配置了 UPDATE_COMMAND，在 Docker 容器模式下建议删除该行以启用宿主机监听更新。'
fi

echo '✅ 已安装并启用宿主机自动更新服务 (hentai-telegram-updater.path)！'
echo '现在可以在 Telegram 中直接发送 /update 自动更新并重启容器。'
