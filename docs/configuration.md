# Configuration

See `examples/config.toml` for a complete example. By default, state is stored
in `~/.local/state/telagent/state.redb`; set `storage.path` to override it.

The service reads `~/.config/telagent/config.toml` by default. The Home Manager
module writes this file.

## Telegram proxy

```toml
[telegram]
proxy = "socks5h://127.0.0.1:7890"
```

You can also export `TELEGRAM_PROXY` in the service environment.

## Notifications and paste

```toml
[notify]
include_last_message = true
forward_steps = true
max_telegram_chars = 3900
child_sessions = false

[paste]
enabled = false
url = "https://cocoon.sereph.us"
threshold_chars = 12000
max_bytes = 4194304
```

With `forward_steps = true` (the default), every assistant text block is sent
as its step finishes, not only the final assistant message. Earlier steps often
contain useful analysis before a tool call. Because the final step is forwarded
too, the completion notification omits the last message to avoid repeating it
and becomes a short "Session finished" card. Set `forward_steps = false` to
return to forwarding only the final message.

Full messages are sent when they fit. Longer messages are split into numbered
Telegram chunks. If paste upload is enabled and a message exceeds
`threshold_chars`, telagent uploads it to
[cocoon](https://github.com/serephus/cocoon) and sends the URL instead. `/export`
also uses this pastebin. Pastes are marked private, so they are readable by URL
but excluded from cocoon's public listing. Paste is opt-in because it sends code
and possibly secrets to a third party.

## Health and reconciliation

telagent probes the opencode health endpoint every
`opencode.health_interval_secs` seconds. A failed probe marks the backend
unreachable and sends one Telegram notice; the next successful probe sends a
recovery notice. Each check times out after `opencode.health_timeout_secs`
seconds.

Sessions stuck in `busy` or `retry` without updates for
`opencode.session_stale_secs` are reconciled against the server so a missed idle
event still produces a result notification. The event stream reconnects after
`opencode.event_idle_timeout_secs` without events, which recovers half-open proxy
connections.

## Security

- Bind the opencode server to `127.0.0.1`.
- If it listens beyond loopback, set `OPENCODE_SERVER_PASSWORD` and configure
  `opencode.password_file`.
- Pairing codes are hashed and expire.
- Permission and question callback buttons expire after
  `security.callback_ttl_secs`.
- Only bound chats can send feedback or approve permissions.
- Permission approval from Telegram is security-sensitive; restrict
  `telegram.allowed_user_ids`.
- Do not enable paste upload if the agent may print secrets.
