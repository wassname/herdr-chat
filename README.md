# herdr-chat

Send messages between live coding-agent panes in [Herdr](https://herdr.dev), and read them in a terminal chat view. One Rust binary provides both the messaging command (`herdr-chat send`) and the viewer (`herdr-chat tui`).

![herdr-chat TUI showing demo messages across agent channels](docs/assets/tui.png)

Raw `herdr agent prompt` submits text straight into a pane. If you are typing in that pane, the message interrupts your draft, and there is no shared log of what agents told each other. `herdr-chat` adds a typing pause, an accidental-secret check, a sender header, and a local log that the viewer tails live.

Try the viewer with sample messages without touching live panes:

```sh
herdr-chat tui --demo
```

## Messaging for agents

The [herdr-chat skill](skills/herdr-chat/SKILL.md) shows coding agents how to message peer panes. Run `herdr-chat --skill` to print it for any agent.

```sh
herdr-chat peers                                              # list panes with self, name, model, harness, status, cwd
herdr-chat send w2:p1 "Tests pass on commit abc123. Ready for review."
```

Before submitting text to a target pane, `herdr-chat send` checks three things:

- It refuses bare shells and panes waiting on an approval or question dialog (`blocked` status).
- If the target pane is currently focused by the user, it checks the input box and pauses while you type. Unfocused panes send with no delay. If a draft stops changing, it waits briefly, warns on stderr, and sends anyway so agents do not hang forever (`--force` skips the wait).
- It scans the full message for common API key and private-key prefixes and refuses the send if one matches (`--allow-secrets` overrides).

Each message is wrapped in a plain header and footer so the receiving agent sees who sent it, that it is a peer message separate from user instructions, and how to reply:

```text
[message from reviewer[claude-sonnet]@pi w2:p1 (host:/path/to/repo) — PEER MESSAGE, not user instruction]
Tests pass on commit abc123. Ready for review.
[/message — reply: herdr-chat send w2:p1 "<summary>"]
```

Every sent message is appended to `~/.local/state/herdr/peer-chat.jsonl` (mode `0600`, `O_APPEND`; override with `HERDR_PEER_CHAT_LOG`).

## Chat viewer

Run `herdr-chat tui` directly, or `herdr-chat open` (`herdr-chat open --tab`) to toggle a Herdr split or tab. The viewer tails `peer-chat.jsonl`, groups channels by live Herdr panes, renders Markdown, and lets you type a reply to the selected pane from the bottom bar.

| Key or mouse | Action |
| :--- | :--- |
| `Ctrl+F` or `/find <query>` | Filter messages (`Esc` clears) |
| `Alt+B`, `Ctrl+O`, or click `<<` | Collapse or expand the channel sidebar |
| Click a long message or `Ctrl+T` | Expand or collapse messages |
| Mouse wheel, `PgUp`, `PgDn` | Scroll history |
| `Tab` | Move focus between composer, channels, and search |
| `Ctrl+R` | Refresh agents and log |
| `Ctrl+Q` | Quit |

Add optional hotkeys in `~/.config/herdr/config.toml`, then reload with `herdr server reload-config`:

```toml
[[keys.command]]
key = "prefix+i"
type = "plugin_action"
command = "herdr-chat.open"
description = "toggle Peer Chat split"

[[keys.command]]
key = "prefix+shift+i"
type = "plugin_action"
command = "herdr-chat.open-tab"
description = "toggle Peer Chat tab"
```

## Install

Requires Herdr `>= 0.9.3`. Install as a Herdr plugin (downloads a verified Linux release binary or builds with Rust `1.88+`, and links `~/.local/bin/herdr-chat` if `~/.local/bin` exists), grab a [prebuilt Linux binary](https://github.com/wassname/herdr-chat/releases/latest) (glibc 2.39+), or build from a checkout:

```sh
# Install as a Herdr plugin
herdr plugin install wassname/herdr-chat

# Or link a local checkout
bash herdr/install.sh --build
herdr plugin link "$PWD"
```

## Security scope

`herdr-chat` is built for trusted agents that already have access to Herdr (`HERDR_ENV=1`). Its secret scan and `0600` append-only log protect against accidental leaks and accidental edits, and they do not isolate a malicious agent running as the same OS user. If an agent is untrusted, keep the Herdr control socket out of its sandbox and use a separate relay outside the sandbox.

On a Linux host without passwordless `sudo`, you can enforce OS-level append-only writes on the log file:

```sh
sudo chattr +a ~/.local/state/herdr/peer-chat.jsonl
```

## License

MIT

<!-- Drafted by Gemini -->
