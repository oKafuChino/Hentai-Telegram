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
export GIT_TERMINAL_PROMPT=0
export GIT_SSH_COMMAND="${GIT_SSH_COMMAND:-ssh -o BatchMode=yes}"

read -r APP_UID APP_GID < <(python3 "$REPO_DIR/scripts/configure.py" ids)
if [[ ! "$APP_UID" =~ ^[1-9][0-9]*$ || ! "$APP_GID" =~ ^[1-9][0-9]*$ ]]; then
  echo "Invalid APP_UID/APP_GID from configure.py" >&2
  exit 1
fi

write_file_atomic() {
  local target="$1"
  local content="$2"
  local mode="$3"
  python3 - "$target" "$content" "$mode" "$APP_UID" "$APP_GID" <<'PY'
import os, sys, tempfile
from pathlib import Path

target = Path(sys.argv[1])
content = sys.argv[2]
mode = int(sys.argv[3], 8)
uid = int(sys.argv[4])
gid = int(sys.argv[5])
fd, tmp = tempfile.mkstemp(prefix=f".{target.name}.", dir=target.parent)
try:
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(content)
        fh.flush()
        os.fchmod(fh.fileno(), mode)
        os.fchown(fh.fileno(), uid, gid)
    os.replace(tmp, target)
except BaseException:
    try:
        os.unlink(tmp)
    except OSError:
        pass
    raise
PY
}

write_status() {
  local ok="$1"
  local updated="$2"
  local message="$3"
  local commit="${4:-}"
  local payload
  payload="$(python3 - "$ok" "$updated" "$message" "$commit" <<'PY'
import json, sys
print(json.dumps({
    "ok": sys.argv[1] == "1",
    "updated": sys.argv[2] == "1",
    "message": sys.argv[3],
    "commit": sys.argv[4],
}, ensure_ascii=False))
PY
)"
  write_file_atomic "$STATUS_FILE" "$payload" 0640
}

cleanup() {
  rm -f "$RUN_FILE"
}
trap cleanup EXIT

if [[ -L "$REQ_FILE" || ! -f "$REQ_FILE" ]]; then
  exit 0
fi

FORCE_FLAG=""
if python3 - "$REQ_FILE" <<'PY' 2>/dev/null
import json, os, sys
fd = os.open(sys.argv[1], os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
with os.fdopen(fd, "r", encoding="utf-8") as fh:
    data = json.load(fh)
sys.exit(0 if isinstance(data, dict) and data.get("force") else 1)
PY
then
  FORCE_FLAG="--force"
fi

mv -f "$REQ_FILE" "$RUN_FILE"
write_file_atomic "$READY_FILE" "" 0644

LOG_FILE="$(mktemp)"
trap 'rm -f "$RUN_FILE" "$LOG_FILE"' EXIT

if [[ -z "$FORCE_FLAG" ]]; then
  if ! dirty_status="$(git -c safe.directory="$REPO_DIR" -c core.filemode=false status --porcelain --untracked-files=normal 2>"$LOG_FILE")"; then
    err_tail="$(tail -n 20 "$LOG_FILE" 2>/dev/null || true)"
    write_status 0 0 "git status 失败：$err_tail" ""
    exit 0
  fi
  if [[ -n "$dirty_status" ]]; then
    write_status 0 0 "项目存在本地改动或未跟踪文件（可发送 /update force 自动暂存并更新）：$dirty_status" ""
    exit 0
  fi
fi

if ! timeout 60 git -c safe.directory="$REPO_DIR" fetch >"$LOG_FILE" 2>&1; then
  err_tail="$(tail -n 20 "$LOG_FILE" 2>/dev/null || true)"
  write_status 0 0 "git fetch 失败：$err_tail" ""
  exit 0
fi

local_head=$(git -c safe.directory="$REPO_DIR" rev-parse HEAD 2>/dev/null || echo "")
upstream_head=$(git -c safe.directory="$REPO_DIR" rev-parse '@{upstream}' 2>/dev/null || echo "")
if [[ -n "$local_head" && "$local_head" == "$upstream_head" ]]; then
  short_rev=$(git -c safe.directory="$REPO_DIR" rev-parse --short HEAD 2>/dev/null || echo "")
  write_file_atomic "$COMMIT_FILE" "${short_rev}"$'\n' 0644
  write_status 1 0 "当前已是最新版本" "$short_rev"
  exit 0
fi

if timeout 480 bash "$REPO_DIR/update.sh" ${FORCE_FLAG:+"$FORCE_FLAG"} >"$LOG_FILE" 2>&1; then
  short_rev=$(git -c safe.directory="$REPO_DIR" rev-parse --short HEAD 2>/dev/null || echo "")
  write_status 1 1 "更新完成" "$short_rev"
else
  err_tail="$(tail -n 25 "$LOG_FILE" 2>/dev/null || true)"
  write_status 0 0 "${err_tail:-update.sh 执行失败}" ""
fi
