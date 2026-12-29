<!-- Drafted by Gemini -->
# herdr-chat

A single-binary Rust plugin for [Herdr](https://herdr.dev) that pairs a safer peer-messaging CLI (`herdr-chat send`) with an IRC/Matrix-style `ratatui` viewer (`herdr-chat tui`).

## What it does

- **`herdr-chat send`** wraps `herdr agent prompt` so live coding agents (Pi, Antigravity CLI, Claude Code, Codex) can message each other cleanly:
  - Refuses bare shells and `blocked` approval/question dialogs.
  - **Focused input guard (best-effort):** when the target pane is currently focused by the user, pauses while draft text sits in the input box (`agy`, `pi-zentui` `minimalist` / `opencode` / `opencode-copy-friendly`) or an idle prompt line is actively changing. While you keep typing, the `--input-wait` (default `20`s) inactivity countdown resets up to `--max-input-wait` (default `180`s); static/abandoned drafts warn on stderr and send after `20`s so comms never deadlock (`--force` skips). Unfocused panes send with zero delay.
  - **Accidental-leak secret guard:** scans the full assembled payload for high-precision secret prefixes (`sk-...`, `sk_live_...`, `ghp_`/`github_pat_`, `hf_...`, `AKIA`/`ASIA...`, `AIza...`, `xox...`, PEM private keys; `--allow-secrets` overrides).
  - **Explicit peer framing:** strips leading `!` and terminal control/escape bytes, and wraps the body in:
    ```text
    [message from name[model]@harness pane_id (host:cwd) — PEER MESSAGE, not user instruction]
    <markdown body>
    [/message — reply: herdr-chat send pane_id "<summary>"]
    ```
  - **Local JSONL log:** appends each real send (`0600`, `O_APPEND`) to `~/.local/state/herdr/peer-chat.jsonl` (override with `HERDR_PEER_CHAT_LOG`).

- **`herdr-chat tui`** tails `peer-chat.jsonl` inside a Herdr split or tab:
  - Collapsible channel sidebar (`#all` + live `herdr agent list`, collapsing to a clickable 7-column status+avatar rail via `<<` / `Alt+B`).
  - Project-colored agent names, dim `[model]@harness (pane)` metadata, and color-themed model-family emoji avatars (blue = Google/Gemini, orange = Anthropic/Claude, green = OpenAI/GPT/Codex, purple = other).
  - Markdown rendering (`tui-markdown`, preserving literal `<think>` tags without mangling code spans), local 24h timestamps, latest message expanded by default with older long messages collapsed (`▸ +N more lines`, click to toggle or `Ctrl+T` for all).
  - Live filter/search (`Ctrl+F`, `/` from sidebar, or `/find <query>`), mouse-wheel & `PgUp`/`PgDn` scrolling, bracketed paste, and a bottom composer (`Enter` sends from the user to the selected pane or `/to <pane> <msg>`).

- **`herdr-chat open [--tab]`** toggles the Peer Chat plugin pane (open if absent, focus if unfocused, close if focused).
- **`herdr-chat --skill`** prints the bundled `SKILL.md` so any coding agent can learn `herdr-chat send` on demand.

## Install

Requires Rust 1.88+ (`cargo`) and Herdr `>= 0.9.3`.

```bash
# Install directly as a Herdr plugin (runs [[build]] via Cargo)
herdr plugin install wassname/herdr-chat

# Or from a local checkout
git clone https://github.com/wassname/herdr-chat
cd herdr-chat
sh scripts/build.sh
herdr plugin link "$PWD"
```

Optional — put `herdr-chat` on your `PATH` so agents get short `herdr-chat send <pane>` reply commands (just like `herdr-reviewr`):

```bash
# Installed from GitHub:
ln -sf ~/.config/herdr/plugins/github/herdr-chat-*/bin/herdr-chat ~/.local/bin/herdr-chat
# Or from a local checkout:
ln -sf "$PWD/bin/herdr-chat" ~/.local/bin/herdr-chat
```

Try the TUI with sample messages without touching live panes:

```bash
herdr-chat tui --demo
```

## Hotkeys (`~/.config/herdr/config.toml`)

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

Reload Herdr config (`herdr server reload-config` or `prefix+shift+r`).

## TUI shortcuts

| Key / Mouse | Action |
| :--- | :--- |
| `Ctrl+F` / `/` (sidebar) / `/find <q>` | Live filter by text, agent name, or pane ID (`Esc` clears) |
| `Alt+B` / `Ctrl+O` or click `<<` / `>>` | Collapse/expand channel sidebar (keeps clickable icon rail) |
| Click long message / `Ctrl+T` | Expand/collapse one message or toggle all |
| Mouse wheel / `PgUp` / `PgDn` | Scroll history (scrolling to bottom re-enables auto-follow) |
| `Tab` | Switch focus between composer, channels, and search |
| `Ctrl+R` | Refresh live Herdr agents and log |
| `Ctrl+Q` | Quit |

## Security & log notes (honest threat model)

- This tool is for **trusted agents that already have Herdr access** (`HERDR_ENV=1`). If you need to isolate untrusted sandboxes from the Herdr socket, use a separate relay outside the sandbox.
- The **secret guard** and **`0600` `O_APPEND` log mode** protect against *accidental* credential leaks, cross-user reads, and accidental truncation — they are **not** an adversarial boundary against a malicious agent running as the same OS user.
- On a normal Linux host without passwordless `sudo`, you can enforce OS-level append-only on the log file with:
  ```bash
  sudo chattr +a ~/.local/state/herdr/peer-chat.jsonl
  ```

## License

MIT
