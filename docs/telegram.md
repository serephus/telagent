# Telegram usage

## Conversations and topics

A forum topic can be bound to one opencode session. Notifications for that
session arrive in the topic, and direct messages in the topic go to it.

General, private chats, and chats without topics are the **unbound area**. They
can hold any number of sessions without a topic. `/new` there creates an unbound
session. Sessions started outside Telegram also belong here: their notifications
go to General of every bound chat until you move them into a topic with
`/topic`.

Commands with a session target resolve from the topic-bound session, an explicit
ID, and the replied-to session. If exactly one session is named, it is used. If
none is named, or if they name different sessions, the command errors instead of
guessing.

`/bind` and `/unbind` apply to the whole chat; topics inherit the chat's binding.
The bot needs administrator rights with **Manage Topics** to create topics.

## Commands

```text
/bind CODE
/unbind
/new [DIRECTORY] [PROMPT]
/compact [ID]
/model
/btw [ID] QUESTION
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

Command messages are deleted after the bot handles them. Picker messages from
`/list` and `/model` are deleted when a button is selected; pagination keeps the
picker open.

Reply to any session message (notifications, "Started session ..." replies, and
feedback acknowledgements) to send feedback to that session. Replies never fall
back to a topic binding: if the replied-to message is not linked to a session,
the bot returns an error.

## Management area

General is the management and unbound-session area.

- `/new [DIRECTORY] [PROMPT]` creates an unbound session in General. In a normal
  topic it creates and binds a session to that topic, unless the topic is
  already bound; then it refuses and keeps the existing session.
- `/list` shows five sessions per page, newest activity first. Tapping a session
  removes the list and sends the topic link, creating the forum topic if missing.
  Use `◀ Newer` / `Older ▶` to page.
- `/topic ID` creates or opens a topic for a session. It accepts an explicit
  session ID, a replied-to session, or this topic's bound session; it errors if
  they are missing or conflict. It requires a forum. A newly created topic is
  seeded with the session's opencode history. Each turn replays only the user
  prompt and the agent's final response; mid-turn replies, tool calls,
  reasoning, patches, and other internal parts are omitted. The newest 20
  Telegram-sized parts are replayed, with a note pointing at `/export` when
  older parts are omitted. The existing messages in General are left in place.
- `/status` and `/help` work normally.
- Plain messages are refused; use `/new`, `/list`, `/topic`, or reply to a
  session message.

Tapping an existing topic returns an **Open topic** URL button using
`t.me/c/<chat>/<thread>`. Bots cannot force the client to navigate; the button
does that when tapped. The button is removed after one minute.

## Session context in General

General can contain interactions for any number of sessions. Every
session-bound message sent to General therefore starts with the session ID,
title, and directory. This covers notifications, assistant steps, feedback
acknowledgements, permission and question answers, model changes, exports, and
command replies. Dedicated topics omit this header because the topic already
identifies the session. The header is repeated on every Telegram chunk of a
long General message.

If the bot cannot create topics, create one manually and run `/new` inside it.

## /new

`/new` creates a session. In a normal topic it binds that topic, unless the
topic is already bound; then it refuses and keeps the existing session. In
General or a private/non-forum chat it creates an unbound session.

Missing directories are created. Without a directory it uses the topic's current
session directory, then `opencode.directory`, then the server default. Relative
paths resolve against the topic or configured directory, and `~/` expands to
your home directory. The first argument is the directory; the rest is sent as
the first prompt. Quote paths that contain spaces:

```text
/new "/home/me/my project" fix the build
/new -- summarize the open issues
```

## /model

`/model` lists available models as buttons with pagination, like `/list`. Tap a
model to switch the replied-to session, or the topic's session for a direct
message. Selecting a model removes the picker and replies with a confirmation.
The current model is marked with a check. `/model` takes no arguments. The
switch applies from the next model call onward.

The V1 backend records the switch with a synthetic no-reply prompt carrying the
selected model. The V2 backend uses the model endpoint.

## /btw

`/btw QUESTION` asks a quick side question about the conversation so far. The
answer uses the session's context and current model, and is not added to the
session history. The session target comes from the bound topic, a replied-to
session message, or an optional `ses_...` session ID at the start of the
command. This command requires the V2 backend.

```text
/btw why did the test in step 2 fail?
```

## /export

`/export` uploads the entire session history to the configured cocoon pastebin
and replies with the URL(s). It uses an explicit session ID, the replied-to
session, or the topic's session for a direct message in a bound topic. In
General or a private chat, use an explicit ID or reply. The paste title defaults
to the session title and can be overridden with `--title`. The paste is revealed
immediately by default; `--reveal` accepts a cocoon publish time such as
`2030-01-01`, `2030-01-01 00:00`, or `2030-01-01T00:00:00Z` (UTC). Quote values
that contain spaces:

```text
/export --title "Release notes" --reveal "2030-01-01 00:00"
```

If the rendered history exceeds `paste.max_bytes`, telagent splits it into
multiple pastes, preferring user-message boundaries. Every part repeats the
session title, ID, directory, and part number at the top. Individual messages
larger than the limit are split at newline or character boundaries.

## Notifications and delivery

Completion notifications include the model and context usage when opencode
reports it. They also include a `Mute` button that suppresses completion
notifications for that session.

Every assistant text block is forwarded as its step finishes, so intermediate
analysis and progress messages are visible without exporting the session. In
that mode the completion notification is a short "Session finished" card
instead of repeating the last message. Set `notify.forward_steps = false` to
forward only the final message. V2 uses `session.text.ended`; V1 uses completed
assistant text parts from `message.part.updated`. Forwarded step messages are
linked to the session, so replying to one sends feedback.

Completion, error, permission, question, and step notifications are written to a
durable per-conversation outbox before they are sent. If Telegram or the proxy is
unavailable, delivery is retried with exponential backoff instead of being
dropped. Permission and question requests become answerable only after their
message is delivered; retries re-check opencode first so already-resolved
requests are discarded. If fetching a completion result fails, the session is
marked notification-pending and retried by the periodic reconciler. Notifications
that exhaust all retry attempts are recorded as dead letters, and `/status` shows
the most recent drops.

Closing a topic drops that session's queued notifications and suppresses further
ones until the topic is reopened. If a topic is deleted, the next send fails and
telagent unbinds the session and falls back to General. Running `/topic` or
tapping a session in `/list` also recovers a closed or deleted binding: a closed
topic is reopened, and a deleted topic is replaced with a new one. If `/topic`
runs inside an unbound topic, that topic is bound to the session instead of
creating another one. When a bound session is deleted, telagent closes its forum
topic.

`/retry [ID]` reschedules queued feedback for a session. `/status` reports queue
depth, backend health, event/retry counters, stale sessions, and the last
delivery error.

## Permissions and questions

`permission.asked` becomes a Telegram message with:

- Allow once
- Always
- Deny

`question.asked` becomes a Telegram message that walks through the request one
question at a time. Tap an option to answer it; single-choice questions advance
to the next question automatically. `◀ Back` and `Next ▶` move between
questions, and the chosen answer is marked with a check. `Submit answers`
appears once every question has an answer and sends them to opencode in one
reply. Text answers still work: reply to the message with an answer to fill the
current question, or send one answer per line to fill several questions at once.

Permission confirmations include the permission name and patterns. Pending
permission and question requests are reconciled with opencode, so expired or
already answered requests are removed and their original Telegram messages are
deleted. Permission confirmation replies stay in history. Link previews are
disabled in bot messages.
