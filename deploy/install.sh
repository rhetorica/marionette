#!/bin/sh
# Installs or updates Marionette's shared files. Run as root:
#   deploy/install.sh [path to the marionette binary]
# Running bots keep the old version until they are restarted.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
binary=${1:-$here/../target/release/marionette}
root=/opt/marionette

[ "$(id -u)" = 0 ] || { echo "install.sh: run this as root" >&2; exit 1; }
[ -f "$binary" ] || { echo "install.sh: no such file: $binary (cargo build --release first?)" >&2; exit 1; }

if ! getent passwd marionette >/dev/null; then
    useradd --system --user-group --no-create-home --home-dir "$root" --shell /usr/sbin/nologin marionette
fi
install -d -m 755 "$root" "$root/shared"
# Moved into place, because a running program's file cannot be written to.
install -m 755 "$binary" "$root/shared/marionette.new"
mv -f "$root/shared/marionette.new" "$root/shared/marionette"
install -m 755 "$here/new-bot.sh" "$root/shared/new-bot"
install -m 644 "$here/marionette@.service" /etc/systemd/system/marionette@.service
if [ -d /etc/logrotate.d ]; then
    install -m 644 "$here/logrotate.conf" /etc/logrotate.d/marionette
else
    echo "install.sh: logrotate is not installed, so chat logs will not be rotated" >&2
fi
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
fi
echo "Installed in $root/shared. Add a bot with: $root/shared/new-bot USERNAME"
