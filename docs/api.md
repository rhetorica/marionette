# The API

Scripts and programs ask Marionette to do things with small JSON requests, by instant message or over HTTP. The commands are the same either way. Names and parameters follow [Corrade](https://grimore.org/secondlife/scripted_agents/corrade/api/commands)'s where they do the same thing, but values are plain JSON: numbers, `true`, lists.

```json
{"token": "...", "command": "tell", "entity": "local", "message": "Good day!"}
```

```json
{"command": "tell", "success": true}
{"command": "sit", "success": false, "error": "the bot sees no object named \"Chair\" within 10 m"}
```

Every request may also have:

- `id`: anything; it comes back in the answer.
- `callback`: a web address that gets the answer in a POST. Over HTTP the request itself is then answered at once with `{"success": true, "accepted": true}`.

What a command returns is in `data`.

## Who may ask

Nobody, until `config.toml` has a token:

```toml
[[token]]
name = "vendors"                 # shown in the log
token = "at least 32 characters; try: openssl rand -hex 24"
commands = ["*", "pay"]          # "*" is everything except pay
owners = ["avatar's UUID"]       # who may use it, themselves or through their objects
hosts = ["127.0.0.1"]            # addresses that may use it without being an avatar
```

A token works only for those in `owners` and `hosts`. There can be several, each with commands of its own. These sections go at the end of the file, below the plain settings.

**By IM**, the grid itself says who sent a message, or who owns the object that did. That cannot be forged.

**Over HTTP**, a script's request has its owner's key in the `X-SecondLife-Owner-Key` header, and Marionette refuses a request without an owner on the list. But anyone who knows the token can write that header, and Linden Lab does not publish the addresses its requests come from. So the header alone is not enough for `pay`. A script proves itself once by IM instead: `authorize` names a random `key`, which then works as that owner's token over HTTP for 24 hours, or until Marionette restarts. An answer with status 403 means it is time for a new one.

```lsl
string BOT = "bot's UUID";
string URL = "https://bots.example.com/examplebot";
string TOKEN = "...";
string key_;

authorize() {
    key_ = (string)llGenerateKey();
    llInstantMessage(BOT, llList2Json(JSON_OBJECT, ["token", TOKEN, "command", "authorize", "key", key_]));
}

ask(string command, list parameters) {
    llHTTPRequest(URL, [HTTP_METHOD, "POST", HTTP_MIMETYPE, "application/json", HTTP_BODY_MAXLENGTH, 16384],
        llList2Json(JSON_OBJECT, ["token", key_, "command", command] + parameters));
}

default {
    state_entry() { authorize(); }
    touch_start(integer n) { ask("getbalance", []); }
    http_response(key request, integer status, list metadata, string body) {
        if (status == 403) authorize();
        else llOwnerSay(body);
    }
}
```

## By instant message

Send the request as the whole message, at most 1023 bytes. An avatar is answered by IM. Objects cannot receive IMs, so an object that wants the answer needs a `callback`, normally from `llRequestURL`. Requests are not shown or kept in the chat logs, and are ignored if the bot was offline when they were sent.

## Over HTTP

Off until the bot is given a port, which must be its own:

```toml
[http]
port = 8101
address = "127.0.0.1"            # "0.0.0.0" to be reachable from outside
trusted_proxies = ["127.0.0.1"]  # a web server in front; none by default
```

Send a POST with the request as its body, to any path. The token may be in an `Authorization: Bearer` header instead. An answer waits up to 55 seconds, so longer commands need a `callback`. Status 200 means the command was tried, and `success` says how it went; 403 means the token is wrong or not yours.

Scripts in Second Life need an address they can reach. Marionette has no encryption of its own, so put it behind a web server that has. For nginx:

```nginx
location /examplebot {
    proxy_pass http://127.0.0.1:8101;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 60s;
}
```

The web server must be in `trusted_proxies`, or its requests are refused: they would all seem to come from this machine. Programs on the machine that go straight to the port then have to send `X-Forwarded-For: 127.0.0.1` themselves.

Callbacks and events only go to Linden Lab's hosts, where scripts have their addresses, and to those named in `callback_hosts = ["example.com"]`.

## Commands

Positions are `[x, y, z]` or `"<x, y, z>"`, in the current region. `agent` is a UUID or a name, `group` the UUID or name of a group the bot is in. An `item` in the world is the UUID of an object, or the name of the nearest such object within `range` metres (10 if left out). An `item` in the inventory is a UUID or a path such as `/Objects/Red Hat`. The commands that start with `get`, and `inventory`, take a list `data` of the fields to return, to keep answers short.

### Talking

| Command | Parameters |
|---|---|
| `tell` | `message`, and `entity`: `local` (with `channel`, `type`: `normal`, `whisper` or `shout`), `avatar` (with `agent`) or `group` (with `group`) |
| `notify` | `action`: `add`, `set`, `remove`, `purge` or `list`; `type`, one or a list; `url`. `set` takes the types away from the token's other addresses |

Event types: `local`, `ownersay`, `regionsayto`, `message` (IMs), `objectim`, `group`, `dialog`, `permission`, `lure`, `teleport`, `sit`, `alert`, `login`. Each event is a POST with its `type` and details. An address that answers 404, or fails ten times in a row, is dropped. Subscriptions are kept in `notifications.toml`.

### Moving

| Command | Parameters |
|---|---|
| `teleport` | `entity`: `region` (the default, with `region` and `position`), `home`, or `landmark` (with `item`) |
| `walkto` | `position`; `speed`; `vicinity`, how close is close enough (2 m); `duration`, the longest it may take, in ms (30000) |
| `follow` | `target`, the UUID of an avatar or object; `speed`; `vicinity` (3 m); `duration`, endless if left out. `action`: `stop` ends it |
| `fly` | `fly`: `true` or `false`; without it, tells which |
| `turnto` | `position` |
| `sit` | `item`, `range`, `offset` |
| `relax` | Sits on the ground |
| `stand` | |

`speed` is `"walk"`, `"run"` or a number of metres per second, which is kept only roughly. While flying is on, `walkto` and `follow` go through the air and mind the height, and the bot goes on flying after a teleport. On foot, height is ignored. Both go in a straight line; `walkto` gives up after six seconds without getting closer. `follow` gives up when it has not seen its target for five seconds. It answers when it starts, and a `callback` gets a second message when it ends.

### Answering

| Command | Parameters |
|---|---|
| `touch` | `item`, `range` |
| `replytoscriptdialog` | `dialog` from the event, or `object`; `button` or `index`, or `text` for a text box. `action`: `ignore` or `purge` |
| `replytoscriptpermissionrequest` | `request` from the event, or `object`; `permissions`, all that were asked for if left out. `action`: `ignore` or `purge`. `debit` is never granted |
| `replytoteleportlure` | `lure` from the event, or `agent`; `action`: `accept`, `decline`, `ignore` or `purge` |

### Wearing and animating

| Command | Parameters |
|---|---|
| `attach` | `attachments`: a list of paths, or of `{"item": path, "point": "LeftHand"}`; `replace`: `true` to take off what is there |
| `detach` | `attachments`: a list of paths, UUIDs or attachment points |
| `getattachments` | |
| `animation` | `item`: the UUID of an animation, or an inventory path; `action`: `start` or `stop`. `type`: `inventory` if the UUID is an item's |
| `inventory` | `action`: `ls`; `path` |

### Looking

| Command | Returns |
|---|---|
| `getselfdata` | Region, position, what it sits on, whether it flies, L$ balance, groups |
| `getavatarsdata` | Avatars in the region, or within `range`. Where `exact` is `false` the position is rough |
| `getobjectsdata` | Up to `limit` (20) objects within `range` (10 m), nearest first |
| `getregiondata` | Name, rating, frame rate, seconds until a restart |
| `batchavatarkeytoname` | The names of `avatars`, a list of UUIDs |
| `batchavatarnametokey` | The UUIDs of `avatars`, a list of names |

The bot only sees objects within its `draw_distance`.

### Groups and money

| Command | Parameters |
|---|---|
| `invite` | `agent`, `group`, `role` (a UUID or name; Everyone if left out). The grid does not confirm invitations, so success means that it did not complain |
| `getbalance` | |
| `pay` | `amount`, `description`, and `entity`: `avatar` (with `agent`), `group` (with `group`) or `object` (with `target`, a UUID) |

`pay` waits for the grid's confirmation. If none comes, the error says so: the money may still have been sent, so check before trying again.

### Others

`listcommands` tells what the token permits. `authorize` is described above.
