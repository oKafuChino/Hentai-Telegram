#!/bin/sh
set -e

PUID=${APP_UID:-1000}
PGID=${APP_GID:-1000}

case "$PUID" in
    ''|0|*[!0-9]*)
        echo "Invalid APP_UID: must be a positive integer (non-root)" >&2
        exit 1
        ;;
esac
case "$PGID" in
    ''|0|*[!0-9]*)
        echo "Invalid APP_GID: must be a positive integer (non-root)" >&2
        exit 1
        ;;
esac

_maybe_wrap_main() {
    case "${1:-}" in
        run|check-config|check-channel|check-storage|check-source|health|backup|backup-r2|restore-r2|-*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# If running as root, adjust user/group and fix directory permissions
if [ "$(id -u)" = "0" ]; then
    if [ "$(id -u app 2>/dev/null)" != "$PUID" ]; then
        usermod -o -u "$PUID" app 2>/dev/null || true
    fi
    if [ "$(id -g app 2>/dev/null)" != "$PGID" ]; then
        groupmod -o -g "$PGID" app 2>/dev/null || true
    fi

    mkdir -p /app-data /storage
    chown -R app:app /app-data /storage 2>/dev/null || true
    chmod -R u+rwX /app-data /storage 2>/dev/null || true

    if _maybe_wrap_main "$1"; then
        set -- python -m hentai_telegram.main "$@"
    fi
    exec gosu app "$@"
else
    if _maybe_wrap_main "$1"; then
        set -- python -m hentai_telegram.main "$@"
    fi
    exec "$@"
fi
