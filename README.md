# Marionette

A lightweight scripted agent for Second Life

by Claude Opus 5.6, with some guidance by Rhetorica

## Status

Early prototype. It logs in, stays connected, gets back to its region after a lost connection or a region restart, relays chat and instant messages through the terminal, logs them, runs as a systemd service, and does what scripts and programs ask of it by instant message or HTTP. The rest of the goals below are still to be built.

```sh
cargo build --release
mkdir bot
target/release/marionette bot
```

The first login must be at a terminal: it asks for the username, the password and, if the account uses one, a two-factor code. It then saves what later starts need in `bot/credentials.toml`. That file can log in as the bot, so only its owner can read it. Type `/help` once logged in.

Settings go in `bot/config.toml`, all optional; these are the defaults:

```toml
username = ""            # asked for at the first login
start = "last"           # or "home", or "Region/x/y/z"
draw_distance = 32.0     # metres
bandwidth_kbps = 500.0   # 100 to 10000
neighbours = false       # also connect to neighbouring regions
reconnect = true         # after a lost connection
kick_retry = 0           # minutes to stay out after a kick, 0 to stay out for good
return_after_login = true # go back to its region if a login ends elsewhere
return_retry = 60        # seconds between attempts to get back
evacuate_to = ""         # "Region/x/y/z" to wait in while its region restarts
chat_logs = true         # keep chat in bot/logs, one file per source
stats_interval = 0       # seconds between CPU and memory reports, 0 for none
callback_hosts = []      # where, besides Linden Lab, answers and events may go
```

A kick is also what a login from elsewhere looks like, so by default the bot stays out after one rather than fight over the account. A kick that follows a region restart notice does not count.

### Controlling it

Scripts, programs and language models can have the bot talk, move, sit, touch, wear things, look around, invite people to groups and pay, with JSON requests by instant message or HTTP. Nobody can until `config.toml` names a token and who may use it, and the web server stays off until the bot has a port. See [docs/api.md](docs/api.md).

### As a service

As root, on a machine with systemd:

```sh
deploy/install.sh                             # or: deploy/install.sh path/to/marionette
/opt/marionette/shared/new-bot examplebot     # creates the bot and does its first login
systemctl enable --now marionette@examplebot
```

Each bot has a directory, `/opt/marionette/<username>`, and a service, `marionette@<username>`. All of them run as the system user `marionette`. Its chat logs are in `logs` there, rotated by logrotate; `journalctl -u marionette@<username>` shows the rest. A bot that needs a person, for a new password or after a kick, stops with exit status 3 and is not started again.

The account must be marked as a scripted agent in its Second Life account settings.

The network code in `vendor/aurora` comes from [Aurora Viewer](https://github.com/Aurora-Viewer/Aurora-Viewer), with small changes listed in its README.

## Motivation

Second Life has a long and rich tradition of supporting "scripted agent" (bot) accounts for use as NPCs, API workarounds, census-takers, and even harnesses for language models. Currently there is an immediate need for a new general-purpose scripted agent client. Our goals:

 - Few external closed-source dependencies.
 - Mainly expected to operate as an NPC controlled by in-world scripts, but still capable of being driven by a tool-using language model, human, or application.
 - Codebase written primarily in Rust.
 - No restrictions on upstream. Useful sources:
   - https://github.com/studio-quire/ibasho (C++)
   - https://github.com/rhetorica/bunseki (C++)
   - https://github.com/Aurora-Viewer/Aurora-Viewer (Rust)
   - https://github.com/FirestormViewer/phoenix-firestorm (C++)
   - https://github.com/secondlife/viewer/ (C++)
   - https://github.com/openmetaversefoundation/libopenmetaverse (C#)
 - License follows our most restrictive source: if we include any Aurora code, then GPLv3, otherwise LGPLv2.1. Tentatively, we are under GPLv3, since working with Aurora code is the path of least resistance, but this is not final.
 - Linux-first. Intended to run as a systemd service.
 - As little graphics code as possible, if any at all.
 - Low CPU and memory usage while idle.
 - An RPC API:
   - JSON-formatted interactions
   - token-based authentication
   - accessible via both SL instant messages (including from objects) and via HTTP
   - supported actions cherrypicked from the list supported by Corrade (https://github.com/rhetorica/SLdocs/tree/main/corrade/html), most of which expose LibOpenMetaverse functions. Assume avatar configuration is largely done using an external client. Exact feature set TBD.
 - Logging of chat messages to separate files by source (either local chat, or the name of an avatar or group for IMs, group IMs, and ad hoc IMs) with standard log rotation.
 - Suitable for running multiple instances simultaneously with different service names. A script to assist with creating new instances. Program files to be stored in /opt/marionette/shared, and per-account services to be stored in /opt/marionette/<username>.
 - Legible, efficient text-based configuration file.
 - Partial RLVa support for key automation activities like sitting, teleporting, and adding or removing attachments. Exact scope to be decided.
 - Some mechanism to allow the operator to connect to a running daemon and access a text-based console, for sending and receiving chat messages and also executing a basic vocabulary of commands (matching those supported over the IM and HTML RPC APIs). This should be spartan, but sufficient for basic use by a language model or human. Loosely the experience should be similar to a classic terminal IRC client, like ircii, and support basic accommodations like scrolling history with Page Up/Page Down, or disabling all window/buffer/termcap functionality to better suit agent users.
 - A mechanism for logging in and entering credentials that does not require any external interface such as a web UI -- this may be best done with an 'interactive' switch, required for the first login, that pulls up the above interface directly in the terminal window.
 - Automatic recovery following disconnection, governed by tunable configuration settings. If the avatar ends up in a different region from the one it left, it should be able to attempt to teleport back to where it was. Also an option to detect region restarts (typically weekly) and, if enabled, evacuate to an alternative location, such as a safe hub, until the restart is complete.
