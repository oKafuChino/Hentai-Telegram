#!/usr/bin/env bash
# Run from the project directory: bash update.sh
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
trap 'echo "更新未完成（行 $LINENO）。配置和数据未删除；请检查错误后重新运行。" >&2' ERR
[[ $(uname -s) == Linux ]] || { echo '仅支持 Linux VPS。' >&2; exit 1; }
[[ -f .env ]] || { echo '未找到 .env，请先运行 bash install.sh。' >&2; exit 1; }
FORCE_UPDATE=0
for arg in "$@"; do
  case "$arg" in
    -f|--force) FORCE_UPDATE=1 ;;
    *) echo "未知参数: $arg (支持 -f / --force)" >&2; exit 1 ;;
  esac
done

command -v git >/dev/null
git rev-parse --is-inside-work-tree >/dev/null
dirty_status=$(git -c core.filemode=false status --porcelain --untracked-files=normal)
if [[ -n "$dirty_status" ]]; then
  if [[ "$FORCE_UPDATE" == 1 ]]; then
    echo '检测到本地改动，已通过 git stash 自动暂存后再更新：'
    echo "$dirty_status"
    git -c core.filemode=false stash push --include-untracked -m "auto-stash before update.sh ($(date -u +%Y%m%dT%H%M%SZ))"
  else
    echo '项目存在本地代码改动或未跟踪文件，请先提交或妥善保存后更新。不会自动覆盖或清理文件。' >&2
    echo "$dirty_status" >&2
    echo '提示：如需自动暂存本地改动并强制继续更新，请运行：bash update.sh --force' >&2
    exit 1
  fi
fi
git rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' >/dev/null 2>&1 || {
  echo '当前分支未配置上游，请先配置 Git 跟踪分支。' >&2; exit 1;
}
if [[ $EUID == 0 ]]; then SUDO=(); else SUDO=(sudo); command -v sudo >/dev/null; fi
"${SUDO[@]}" docker compose version >/dev/null
"${SUDO[@]}" docker info >/dev/null
old_commit=$(git rev-parse HEAD)
git -c core.filemode=false pull --ff-only
"${SUDO[@]}" docker compose config --quiet

"${SUDO[@]}" docker compose build --pull app
"${SUDO[@]}" docker compose run --rm --no-deps app check-config

backup_dir="data/backups/$(date -u +%Y%m%dT%H%M%SZ)-$$"
"${SUDO[@]}" install -d -m 700 "$backup_dir"
printf '升级前提交：%s\n备份目录：%s\n' "$old_commit" "$backup_dir"
"${SUDO[@]}" docker compose stop app
backup_items=(.env)
for directory in data/app; do
  [[ ! -d "$directory" ]] || backup_items+=("$directory")
done
(umask 077 && "${SUDO[@]}" tar -czf "$backup_dir/state.tar.gz" -- "${backup_items[@]}")
"${SUDO[@]}" chmod 600 "$backup_dir/state.tar.gz"
echo '已备份配置和服务数据库。'

read -r APP_UID APP_GID < <(python3 scripts/configure.py ids)
"${SUDO[@]}" install -d -m 750 -o "$APP_UID" -g "$APP_GID" data data/app data/storage
"${SUDO[@]}" chown "$APP_UID:$APP_GID" data
new_commit=$(git rev-parse --short HEAD 2>/dev/null || echo "")
if [[ -n "$new_commit" ]]; then
  printf '%s\n' "$new_commit" | "${SUDO[@]}" tee data/app/.app_commit >/dev/null
  "${SUDO[@]}" chmod 644 data/app/.app_commit
fi
if command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet hentai-telegram-updater.path 2>/dev/null; then
  chmod +x scripts/host_update_runner.sh 2>/dev/null || true
  "${SUDO[@]}" touch data/app/.host_updater_ready
  "${SUDO[@]}" chmod 644 data/app/.host_updater_ready
fi
for directory in data/app data/storage; do
  "${SUDO[@]}" install -d -m 750 -o "$APP_UID" -g "$APP_GID" "$directory"
  "${SUDO[@]}" chown -R "$APP_UID:$APP_GID" "$directory"
done

"${SUDO[@]}" docker compose up -d --no-deps app
"${SUDO[@]}" docker compose ps
echo 'Hentai-Telegram 更新完成！'
echo '日志：sudo docker compose logs --tail 100 app'
