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
    find -P /app-data /storage ! -type l \( ! -user "$PUID" -o ! -group "$PGID" \) -exec chown -h "${PUID}:${PGID}" -- {} +
    find -P /app-data /storage ! -type l -type d ! -perm -u=rwx -exec chmod u+rwx -- {} +
    find -P /app-data /storage ! -type l -type f ! -perm -u=rw -exec chmod u+rw -- {} +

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
