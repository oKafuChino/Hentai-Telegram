#!/usr/bin/env bash
# Executed on the host by systemd when data/app/update.request appears.
set -Eeuo pipefail

REPO_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd -- "$REPO_DIR"

DATA_APP="$REPO_DIR/data/app"
REQ_FILE="$DATA_APP/update.request"
RUN_FILE="$DATA_APP/update.running"
STATUS_FILE="$DATA_APP/update.status"
COMMIT_FILE="$DATA_APP/.app_commit"
READY_FILE="$DATA_APP/.host_updater_ready"

mkdir -p "$DATA_APP"

read -r APP_UID APP_GID < <(python3 "$REPO_DIR/scripts/configure.py" ids 2>/dev/null || echo "1000 1000")

write_status() {
  local ok="$1"
  local updated="$2"
  local message="$3"
  local commit="${4:-}"
  python3 - "$STATUS_FILE" "$ok" "$updated" "$message" "$commit" <<'PY'
import json, sys, tempfile
from pathlib import Path

status_path = Path(sys.argv[1])
payload = {
    "ok": sys.argv[2] == "1",
    "updated": sys.argv[3] == "1",
    "message": sys.argv[4],
    "commit": sys.argv[5],
}
fd, tmp = tempfile.mkstemp(prefix=".update_status.", dir=status_path.parent)
with open(fd, "w", encoding="utf-8") as fh:
    json.dump(payload, fh, ensure_ascii=False)
Path(tmp).chmod(0o644)
Path(tmp).replace(status_path)
PY
  chown "$APP_UID:$APP_GID" "$STATUS_FILE" 2>/dev/null || true
}

cleanup() {
  rm -f "$RUN_FILE"
}
trap cleanup EXIT

if [[ ! -f "$REQ_FILE" ]]; then
  exit 0
fi

FORCE_FLAG=""
if python3 -c "import json,sys; d=json.load(open(sys.argv[1], encoding='utf-8')); sys.exit(0 if d.get('force') else 1)" "$REQ_FILE" 2>/dev/null; then
  FORCE_FLAG="--force"
fi

mv -f "$REQ_FILE" "$RUN_FILE"
touch "$READY_FILE"
chmod 644 "$READY_FILE"
chown "$APP_UID:$APP_GID" "$READY_FILE" 2>/dev/null || true

LOG_FILE="$(mktemp)"
trap 'rm -f "$RUN_FILE" "$LOG_FILE"' EXIT

if [[ -z "$FORCE_FLAG" ]]; then
  dirty_status=$(git -c core.filemode=false status --porcelain --untracked-files=normal 2>&1 || true)
  if [[ -n "$dirty_status" ]]; then
    write_status 0 0 "项目存在本地改动或未跟踪文件（可发送 /update force 自动暂存并更新）：$dirty_status" ""
    exit 0
  fi
fi

if ! git fetch >"$LOG_FILE" 2>&1; then
  err_tail="$(tail -n 20 "$LOG_FILE" 2>/dev/null || true)"
  write_status 0 0 "git fetch 失败：$err_tail" ""
  exit 0
fi

local_head=$(git rev-parse HEAD 2>/dev/null || echo "")
upstream_head=$(git rev-parse '@{upstream}' 2>/dev/null || echo "")
if [[ -n "$local_head" && "$local_head" == "$upstream_head" ]]; then
  short_rev=$(git rev-parse --short HEAD 2>/dev/null || echo "")
  printf '%s\n' "$short_rev" >"$COMMIT_FILE"
  chmod 644 "$COMMIT_FILE"
  chown "$APP_UID:$APP_GID" "$COMMIT_FILE" 2>/dev/null || true
  write_status 1 0 "当前已是最新版本" "$short_rev"
  exit 0
fi

if bash "$REPO_DIR/update.sh" ${FORCE_FLAG:+"$FORCE_FLAG"} >"$LOG_FILE" 2>&1; then
  short_rev=$(git rev-parse --short HEAD 2>/dev/null || echo "")
  write_status 1 1 "更新完成" "$short_rev"
else
  err_tail="$(tail -n 25 "$LOG_FILE" 2>/dev/null || true)"
  write_status 0 0 "${err_tail:-update.sh 执行失败}" ""
fi
