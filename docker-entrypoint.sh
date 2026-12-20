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

if [ "$(id -u)" = "0" ]; then
    mkdir -p /app-data /storage
    chown -R "${PUID}:${PGID}" /app-data /storage 2>/dev/null || true
    chmod -R u+rwX /app-data /storage 2>/dev/null || true

    if _maybe_wrap_main "$1"; then
        set -- master-rs "$@"
    fi
    exec su-exec "${PUID}:${PGID}" "$@"
else
    if _maybe_wrap_main "$1"; then
        set -- master-rs "$@"
    fi
    exec "$@"
fi
