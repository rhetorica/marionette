#!/bin/sh
# Sets up a bot of its own, with its first login. Run as root:
#   /opt/marionette/shared/new-bot USERNAME
# USERNAME is the account's name, such as "examplebot" or "Example Bot".
set -eu

root=/opt/marionette
[ $# = 1 ] || { echo "usage: new-bot USERNAME" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "new-bot: run this as root" >&2; exit 1; }

# The service and the directory are named after the account: example.bot.
name=$(printf '%s' "$1" | tr 'A-Z ' 'a-z.' | sed 's/\.resident$//')
case $name in
    '' | shared | .* | *[!a-z0-9._-]*) echo "new-bot: not a username: $1" >&2; exit 2 ;;
esac
dir=$root/$name
[ ! -e "$dir" ] || { echo "new-bot: $dir already exists" >&2; exit 1; }

install -d -m 700 -o marionette -g marionette "$dir"
cat > "$dir/config.toml" <<END
username = "$name"
# Where to log in: "last", "home" or "Region/x/y/z".
start = "last"
# Where to wait while the region restarts, as "Region/x/y/z"; "" to stay.
evacuate_to = ""

# To let scripts and programs control it, fill in and uncomment these; the
# port must be this bot's own. docs/api.md explains them.
#[http]
#port = 8101
#
#[[token]]
#name = "mine"
#token = "$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')"
#commands = ["*"]
#owners = ["UUID of the avatar who may use it"]
END
chown marionette:marionette "$dir/config.toml"
chmod 600 "$dir/config.toml"

echo "Created $dir."
echo "Log in once now, to save the password. Type /quit when it says it is logged in."
if ! runuser -u marionette -- "$root/shared/marionette" "$dir"; then
    echo "The login did not work. To try again:" >&2
    echo "  runuser -u marionette -- $root/shared/marionette $dir" >&2
    exit 1
fi
echo "To start it now and at every boot:"
echo "  systemctl enable --now marionette@$name"
echo "What it does:  journalctl -fu marionette@$name"
