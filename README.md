# telagent

A Telegram bridge for a local [opencode](https://opencode.ai) server.

- bind a Telegram chat to an opencode instance
- give each forum topic its own session
- get notified when sessions finish, fail, or need input
- see every assistant step as it is produced, not just the final message
- reply to notifications to send feedback
- approve permissions and answer questions from Telegram

Both the opencode V1 and V2 HTTP APIs are supported through an
`OpenCodeBackend` trait. Select one with `opencode.backend = "v1"` or `"v2"`.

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

## Quick start

Requirements:

- opencode V1 or V2
- a local opencode server, by default at `http://127.0.0.1:4096`
- a Telegram bot token from [@BotFather](https://t.me/BotFather)
- Home Manager on NixOS for the provided module

Add telagent as a flake input:

```nix
{
  inputs.telagent.url = "github:serephus/telagent";
}
```

Import the Home Manager module and configure the essentials:

```nix
{
  imports = [ inputs.telagent.homeManagerModules.default ];

  services.telagent = {
    enable = true;

    opencode.url = "http://127.0.0.1:4096";
    telegram.botTokenFile = "/run/secrets/telagent-bot";
    telegram.allowedUserIds = [ 123456789 ];
  };
}
```

The module writes `~/.config/telagent/config.toml` and creates a user service.
The Telegram token is read at runtime and never copied into the Nix store.

Pair the chat:

```bash
telagent pair
```

Then send the printed code to the bot:

```text
/bind ABCD-EFGH
```

See [setup](docs/setup.md) for the opencode server, TUI attachment, V2 discovery,
and the full Home Manager example.

## Sessions and topics

A forum topic can be bound to one opencode session. Notifications for that
session arrive in the topic, and messages in the topic go to it.

General, private chats, and chats without topics are the unbound area. They can
hold any number of sessions. `/new` there creates an unbound session. Sessions
started outside Telegram also belong here: their notifications go to General of
every bound chat until you move them into a topic with `/topic`. A new topic is
seeded with each turn's user prompt and final agent response, without mid-turn
replies, tool calls, or reasoning. Session-bound messages in General carry a
session ID, title, and directory header; topic messages omit it.

Commands with a session target resolve from the topic-bound session, an explicit
ID, and the replied-to session. They error instead of guessing if the target is
missing or ambiguous.

```text
/bind CODE       /unbind          /new [DIR] [PROMPT]
/compact [ID]    /model           /btw [ID] QUESTION
/list            /topic ID        /status
/mute [ID]       /unmute [ID]     /abort [ID]
/export [ID]     /retry [ID]      /help
```

See [Telegram usage](docs/telegram.md) for command details, notifications,
permissions, questions, and export behaviour.

## Configuration

Configuration lives in `~/.config/telagent/config.toml`. See
[`examples/config.toml`](examples/config.toml) for a complete example and
[configuration](docs/configuration.md) for proxy, notification, paste, health,
and security settings.

By default, state is stored in `~/.local/state/telagent/state.redb`.

## Documentation

- [Setup](docs/setup.md)
- [Telegram usage](docs/telegram.md)
- [Configuration](docs/configuration.md)
- [Development](docs/development.md)

## Development

```bash
cargo fmt
cargo clippy
cargo test
nix build 'path:.#default' --no-link
```
