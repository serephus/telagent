# Setup

## Requirements

- opencode V1 or V2 (V2 tested with `2.3.0`)
- a local opencode server, by default at `http://127.0.0.1:4096`
- a Telegram bot token from [@BotFather](https://t.me/BotFather)
- Home Manager on NixOS for the provided module

telagent runs as a user service. It does not open a public port and does not need
port forwarding.

## opencode server

Home Manager has `programs.opencode.web.enable`, which runs `opencode serve`:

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

The option is named `web`, but it does not open a browser.

Use the shared server from the TUI:

```bash
opencode attach http://127.0.0.1:4096
```

Stock `opencode` starts its own private server, which telagent cannot monitor.
Use `opencode attach`, or wrap the command:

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

Add telagent as a flake input and import the module:

```nix
{
  inputs.telagent.url = "github:serephus/telagent";
}
```

Example Home Manager module:

```nix
homeManager = { pkgs, osConfig, ... }: {
  imports = [ inputs.telagent.homeManagerModules.default ];

  services.telagent = {
    enable = true;

    opencode.url = "http://127.0.0.1:4096";
    # opencode.directory = "/home/me/dev";
    # opencode.passwordFile = osConfig.vaultix.secrets.opencode-server.path;

    telegram.botTokenFile = osConfig.vaultix.secrets.telagent-bot.path;
    telegram.allowedUserIds = [ 123456789 ];
    # telegram.proxy = "socks5h://127.0.0.1:7890";

    notify = {
      onIdle = true;
      onError = true;
      permissions = true;
      questions = true;
      includeLastMessage = true;
      forwardSteps = true;
      childSessions = false;
    };

    paste.enabled = false;
  };
};
```

The module writes `~/.config/telagent/config.toml` and creates
`systemd.user.services.telagent`. The Telegram token is read from
`telegram.botTokenFile` at runtime and is never copied into the Nix store.

## Pairing

Generate a one-time code:

```bash
telagent pair
```

Send it to the bot:

```text
/bind ABCD-EFGH
```

The code expires after `security.pairingTtlSecs` seconds and can only be used
once. If `telegram.allowedUserIds` is non-empty, only those users can bind and
interact with the bot.

## OpenCode V2

Set the backend explicitly:

```toml
[opencode]
backend = "v2"
url = "http://127.0.0.1:4096"
# password_file = "/run/secrets/opencode-server-password"
```

V2 service discovery is also available:

```toml
[opencode]
backend = "v2"
auto_discover = true
# service_file = "/home/me/.local/state/opencode/service.json"
```

Discovery reads `url` or `host`/`hostname` + `port`, and supports `headers`,
`token`, or `password` auth fields. An explicit `opencode.url` is used if
discovery fails.

The V2 adapter uses `/api/info`, `/api/event`, `/api/session`,
`/api/session/active`, `/api/session/{id}/message`, `/api/session/{id}/prompt`,
`/api/session/{id}/generate`, `/api/session/{id}/interrupt`,
`/api/session/{id}/compact`, permission replies, and form replies. V2 replaced
question endpoints with forms; telagent maps form fields onto the Telegram
question flow and converts selected labels back into form values.
