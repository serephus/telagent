# telagent

A Telegram bridge for a local [opencode](https://opencode.ai) server.

It lets you:

- bind a Telegram chat to one local opencode instance,
- give each forum topic its own opencode session, with an unbound General/private area for the rest,
- receive a message when a session finishes or fails,
- reply to a session message to send feedback back into that session,
- approve or deny opencode permission requests from Telegram,
- answer opencode questions from Telegram.

Both the opencode V1 and V2 HTTP APIs are supported behind an `OpenCodeBackend`
trait. Set `opencode.backend = "v1"` or `"v2"`. The V2 adapter targets the
current V2 server API (opencode 2.3 and newer); the V1 adapter targets the
legacy V1 server API.

## How it works

```text
Telegram
   | long polling
   v
telagent (Rust + teloxide)
   | HTTP + SSE
   v
local opencode server (127.0.0.1:4096)
   |
   +-- redb state: bindings, conversations, sessions, pending requests, outbox
```

telagent runs as a user service. It does not open a public port and does not
need port forwarding.

## Requirements

- opencode V1 or V2 (V2 tested with `2.3.0`).
- A local opencode server reachable at `http://127.0.0.1:4096`.
- Home Manager on NixOS if you want the provided module.
- A Telegram bot token from [@BotFather](https://t.me/BotFather).

Home Manager has `programs.opencode.web.enable`, which creates a user service
that runs `opencode serve`. Use that as the persistent backend:

```nix
programs.opencode = {
  enable = true;

  web = {
    enable = true;
    extraArgs = [
      "--hostname" "127.0.0.1"
      "--port" "4096"
    ];
  };
};
```

The option is named `web`, but the service runs `opencode serve`; it does not
open a browser.

To use the TUI with that server:

```bash
opencode attach http://127.0.0.1:4096
```

Stock `opencode` starts its own private server and will not be monitored. Use
`opencode attach`, or add a shell wrapper in your Nix config:

```nix
programs.bash.initExtra = ''
  opencode() {
    case "''${1:-}" in
      completion|acp|mcp|attach|run|debug|providers|agent|upgrade|uninstall|serve|web|models|stats|export|import|github|pr|session|plugin|db)
        command opencode "$@"
        ;;
      *)
        command opencode attach http://127.0.0.1:4096 "$@"
        ;;
    esac
  }
'';
```

## Home Manager

Add telagent as a flake input, then import the module:

```nix
{
  inputs.telagent.url = "github:serephus/telagent";
}
```

Example den aspect or Home Manager module:

```nix
homeManager = { pkgs, osConfig, ... }: {
  imports = [ inputs.telagent.homeManagerModules.default ];

  services.telagent = {
    enable = true;

    opencode.url = "http://127.0.0.1:4096";
    # opencode.directory = "/home/me/dev";
    # opencode.passwordFile = osConfig.vaultix.secrets.opencode-server.path;

    telegram.botTokenFile =
      osConfig.vaultix.secrets.telagent-bot.path;
    telegram.allowedUserIds = [ 123456789 ];
    # telegram.proxy = "socks5h://127.0.0.1:7890";

    notify = {
      onIdle = true;
      onError = true;
      permissions = true;
      questions = true;
      includeLastMessage = true;
      childSessions = false;
    };

    paste.enabled = false;
  };
};
```

The module writes `~/.config/telagent/config.toml` and creates
`systemd.user.services.telagent`.

The Telegram token is read from `telegram.botTokenFile` at runtime. It is never
copied into the Nix store.

## Pairing

1. Generate a one-time code:

   ```bash
   telagent pair
   ```

2. Send the printed code to your bot:

   ```text
   /bind ABCD-EFGH
   ```

The code expires after `security.pairingTtlSecs` seconds and can only be used
once.

If `telegram.allowedUserIds` is non-empty, only those Telegram users can bind
and interact with the bot. An empty list relies on the pairing code alone.

## Conversations and topics

A forum topic can be bound to one opencode session. Notifications for that
session arrive in the topic, and direct messages in the topic go to it.

General, private chats, and chats without topics are the **unbound area**. They
can hold any number of sessions that do not have a topic. `/new` there creates an
unbound session that stays in General/private; its notifications and reply
targets appear there. Plain messages there are refused because there is no
active session to choose — reply to a session message instead.

There is no active session and no `/use`. Commands with a session target resolve
from the topic-bound session, an explicit ID, and the replied-to session. All
three are optional; if none is available or they point to different sessions,
the command errors instead of guessing.

`/bind` and `/unbind` apply to the whole chat; topics inherit the chat's binding.

### General, /list, and /topic

General is the management and unbound-session area. The bot needs administrator
rights with **Manage Topics** to create topics.

- `/new [DIRECTORY] [PROMPT]` creates an unbound session in General. In a normal
  topic it creates and binds a session to that topic, unless the topic is
  already bound — then it refuses and keeps the existing session.
- `/list` shows five newest sessions per page with a button per session.
  Tapping a session removes the list and sends the topic link, creating the
  forum topic if missing. Use `◀ Newer` / `Older ▶` to page.
- `/topic ID` creates or opens a topic for a session. It accepts an explicit
  session ID, a replied-to session, or this topic's bound session; it errors if
  they are missing or conflict. It requires a forum.
- `/status` and `/help` work normally.
- Plain messages are refused; use `/new`, `/list`, `/topic`, or reply to a
  session message.

Tapping an existing topic returns an **Open topic** URL button using
`t.me/c/<chat>/<thread>`. Bots cannot force the client to navigate; the button
does that when tapped. The button is removed after one minute.

If the bot cannot create topics, create one manually and run `/new` inside it.

Sessions started outside Telegram have no conversation and no home area until
you bind them with `/topic` or run `/new` in a manually created topic. Unbound
session notifications are sent to their home General/private chat. Closing a
topic drops that session's queued notifications and suppresses further ones
until the topic is reopened. If a topic is deleted, the next send fails; telagent
unbinds the session and falls back to General. When a bound session is deleted,
telagent closes its forum topic.

## Telegram commands

```text
/bind CODE
/unbind
/new [DIRECTORY] [PROMPT]
/compact [ID]
/model
/list
/topic ID
/status
/mute [ID]
/unmute [ID]
/abort [ID]
/export [ID] [--title TITLE] [--reveal TIME]
/retry [ID]
/help
```

Command messages are deleted after the bot finishes handling them. Picker
messages from `/list` and `/model` are deleted when a session or model button is
selected; pagination keeps the picker open.

Reply to any session message (notifications, "Started session ..." replies, and
feedback acknowledgements) to send feedback to that session. Replies never fall
back to a conversation session: if the replied-to message is not linked to a
session, the bot returns an error. Feedback that cannot be delivered immediately
is queued and retried with exponential backoff; `/retry [ID]` reschedules queued
feedback for a session, and `/status` reports queue depth, backend health,
event/retry counters, stale sessions, and the last delivery error.

Commands with a session target resolve from the topic-bound session, an
explicit ID, and the replied-to session. All three are optional. If exactly one
session is named, it is used. If none is named, or if they name different
sessions, the command returns an error instead of guessing. A reply to a message
that is not linked to a session also errors instead of falling back to the
topic. `/status` shows the topic-bound session and reports pending requests for
the conversation.

`/list` lists sessions with buttons; use it to open a topic for a session.

`/topic ID` creates or opens a forum topic for an existing session. It works for
sessions started locally in opencode as well as sessions created by telagent.

`/export` uploads the entire session history to the configured cocoon pastebin
and replies with the URL(s). It uses an explicit session ID, the replied-to
session, or the topic's session for a direct message in a bound topic. In
General or a private chat, use an explicit ID or reply. The paste title defaults
to the session title
and can be overridden with `--title`. The paste is revealed immediately by
default; `--reveal` accepts a cocoon publish time such as `2030-01-01`,
`2030-01-01 00:00`, or `2030-01-01T00:00:00Z` (UTC). Quote values that contain
spaces:

```text
/export --title "Release notes" --reveal "2030-01-01 00:00"
```

If the rendered history exceeds `paste.max_bytes`, telagent splits it into
multiple pastes, preferring user-message boundaries. Every part repeats the
session title, ID, directory, and part number at the top. Individual messages
larger than the limit are split at newline or character boundaries.

`/new` creates a session. In a normal topic it binds that topic, unless the
topic is already bound — then it refuses and keeps the existing session. In
General or a private/non-forum chat it creates an unbound session that stays in
that area.
Missing directories are created. Without a directory it uses the topic's current
session directory, then `opencode.directory`, then the server default. Relative
paths resolve against the topic or configured directory, and `~/` expands to
your home directory.
The first argument is the directory; the rest is sent as the first prompt.
Quote paths that contain spaces:

```text
/new "/home/me/my project" fix the build
/new -- summarize the open issues
```

`/compact` compacts the session given by ID, the replied-to session, or the
topic's session for a direct message in a bound topic.

`/model` lists the available models as buttons with pagination, like `/list`.
Tap a model to switch the replied-to session, or the topic's session for a
direct message. Selecting a model removes the picker and replies with a
confirmation. The current model is marked with a check for the selected
session. `/model` takes no arguments. The switch applies from the next model
call onward. Both the V1 and V2 backends are supported; the V1 backend records
the switch by sending a synthetic no-reply prompt that carries the selected
model.

Notifications also include a `Mute` inline button that suppresses completion
notifications for that session.

Completion notifications include the model and context usage when opencode
reports it.

Completion, error, permission, and question notifications are written to a
durable per-conversation outbox before they are sent. If Telegram or the proxy is
unavailable, delivery is retried with exponential backoff instead of being
dropped. Permission and question requests become answerable only after their
message is delivered, and retries re-check opencode first so already-resolved
requests are discarded. If fetching a completion result fails, the session is
marked notification-pending and retried by the periodic reconciler. Notifications
that exhaust all retry attempts are recorded as dead letters, and `/status` shows
the most recent drops.

telagent probes the opencode health endpoint every `opencode.health_interval_secs`
seconds. A failed probe marks the backend unreachable and sends one Telegram
notice; the next successful probe sends a recovery notice. Each check times out
after `opencode.health_timeout_secs` seconds. Sessions stuck in `busy` or `retry`
without updates for `opencode.session_stale_secs` are reconciled against the
server so a missed idle event still produces a result notification. The event
stream reconnects after `opencode.event_idle_timeout_secs` without events, which
recovers half-open proxy connections.

## Permissions and questions

`permission.asked` becomes a Telegram message with:

- Allow once,
- Always,
- Deny.

`question.asked` becomes a Telegram message with option buttons when there is a
single question. For custom or multi-question requests, reply to the message
with text. For multiple questions, send one answer per line.

Permission confirmations include the permission name and patterns. Pending
permission and question requests are reconciled with opencode, so expired or
already answered requests are removed and their original Telegram messages are
deleted. Permission confirmation replies stay in history. Link previews are
disabled in bot messages.

## Configuration

See `examples/config.toml`. The service uses
`~/.local/state/telagent/state.redb` unless `storage.path` is set.

Telegram connectivity can use a proxy:

```toml
[telegram]
proxy = "socks5h://127.0.0.1:7890"
```

or export `TELEGRAM_PROXY` in the service environment.

Notable settings:

```toml
[notify]
include_last_message = true
max_telegram_chars = 3900
child_sessions = false

[paste]
enabled = false
url = "https://cocoon.sereph.us"
threshold_chars = 12000
max_bytes = 4194304
```

Full messages are sent when they fit. Longer messages are split into numbered
Telegram chunks. If paste upload is enabled and the message exceeds
`threshold_chars`, telagent uploads it to [cocoon](https://github.com/serephus/cocoon)
and sends the URL instead. `/export` also uses this pastebin. Pastes are marked
private, so they are readable by URL but excluded from cocoon's public listing.
Paste is opt-in because it sends code and possibly secrets to a third party.

## Security

- The opencode server should bind to `127.0.0.1`.
- If it listens beyond loopback, set `OPENCODE_SERVER_PASSWORD` and configure
  `opencode.passwordFile`.
- Pairing codes are hashed and expire.
- Permission and question callback buttons expire after
  `security.callback_ttl_secs`.
- Only bound chats can send feedback or approve permissions.
- Permission approval from Telegram is security-sensitive; restrict
  `telegram.allowedUserIds`.
- Do not enable paste upload if the agent may print secrets.

## Development

```bash
cargo fmt
cargo clippy
cargo test
nix build 'path:.#default' --no-link
```

`Cargo.lock` must be tracked for a normal flake build (`nix build .#default`).
The `path:.` form is useful while the tree is still dirty.

## V2

Set:

```toml
[opencode]
backend = "v2"
url = "http://127.0.0.1:4096"
# password_file = "/run/secrets/opencode-server-password"
```

The V2 adapter uses `/api/info`, `/api/event`, `/api/session`,
`/api/session/active`, `/api/session/{id}/message`,
`/api/session/{id}/prompt`, `/api/session/{id}/interrupt`,
`/api/session/{id}/compact`, permission replies, and form replies. V2 replaced
the question endpoints with forms; telagent maps each form field onto the
Telegram question flow and converts the selected labels back into form values.

Automatic V2 service discovery is available:

```toml
[opencode]
backend = "v2"
auto_discover = true
# service_file = "/home/me/.local/state/opencode/service.json"
```

Discovery reads `url` or `host`/`hostname` + `port`, and supports `headers`,
`token`, or `password` auth fields. An explicit `opencode.url` is still used if
discovery fails.
