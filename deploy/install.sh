#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/drizzleserv"
SERVICE_SRC="$ROOT/deploy/drizzleserv.service"
CONFIG_SRC="$ROOT/deploy/config.example.yaml"

CONFIG_DIR=/etc/drizzleserv
CONFIG="$CONFIG_DIR/config.yaml"
CONTENT_DIR=/var/www/md
SERVICE=/etc/systemd/system/drizzleserv.service

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this script with sudo: sudo $0" >&2
    exit 1
fi

if [ ! -x "$BIN" ]; then
    echo "Release binary not found: $BIN" >&2
    echo "Build it first as your normal user: cargo build --release" >&2
    exit 1
fi

install -m 755 "$BIN" /usr/local/bin/drizzleserv

if ! id -u drizzleserv >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin drizzleserv
fi

install -d -m 755 "$CONFIG_DIR" "$CONTENT_DIR"

if [ -e "$CONFIG" ]; then
    echo "Keeping existing config: $CONFIG"
else
    install -m 644 "$CONFIG_SRC" "$CONFIG"
    echo "Installed example config: $CONFIG"
fi

if [ ! -e "$CONTENT_DIR/index.md" ] && [ ! -e "$CONTENT_DIR/index.html" ] && [ ! -e "$CONTENT_DIR/index.htm" ]; then
    printf '# Hello from drizzleserv\n' > "$CONTENT_DIR/index.md"
    chmod 644 "$CONTENT_DIR/index.md"
    echo "Created a start page: $CONTENT_DIR/index.md"
fi

install -m 644 "$SERVICE_SRC" "$SERVICE"
systemctl daemon-reload

if ! runuser -u drizzleserv -- /usr/local/bin/drizzleserv --config "$CONFIG" --check; then
    echo "Config check failed. Fix $CONFIG or the template it points to, then run this script again." >&2
    exit 1
fi

systemctl enable drizzleserv

if ! systemctl restart drizzleserv; then
    echo "drizzleserv failed to start. Check: journalctl -u drizzleserv -n 50 --no-pager" >&2
    exit 1
fi

systemctl status drizzleserv --no-pager || true
echo
echo "drizzleserv is running. Try: curl -i http://127.0.0.1/"
