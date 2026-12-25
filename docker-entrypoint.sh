#!/bin/sh
# Starts crdl as PUID:PGID (default 1000:1000). When started as root, the
# volume folders are created and handed to that user first, so no manual
# mkdir/chown is needed on the host.
set -e
PUID="${PUID:-1000}"
PGID="${PGID:-1000}"

if [ "$(id -u)" = "0" ]; then
    mkdir -p /config /downloads
    for dir in /config /downloads; do
        if [ "$(stat -c %u:%g "$dir")" != "$PUID:$PGID" ]; then
            chown "$PUID:$PGID" "$dir"
        fi
    done
    exec setpriv --reuid="$PUID" --regid="$PGID" --clear-groups crdl "$@"
fi

exec crdl "$@"
