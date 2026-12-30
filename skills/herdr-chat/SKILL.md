---
name: herdr-chat
description: "Safe peer messaging between live Herdr coding-agent panes (`herdr-chat send`) and IRC/Matrix-style TUI viewer (`herdr-chat tui`). Requires HERDR_ENV=1."
---

# herdr-chat

Send peer messages between live coding-agent panes in Herdr and watch them in an IRC/Matrix-style TUI.

Verify you are inside Herdr and list live peers (pane ID, `*` on yourself, name, model, harness, status, last-active age, cwd, and session ID for `asf -r <session>`):

```bash
test "${HERDR_ENV:-}" = 1
herdr-chat peers               # add --workspace, --cwd, or --json
```

## Send a peer message

```bash
herdr-chat send --dry-run <pane-or-name> "<message>"   # preview without sending
herdr-chat send <pane-or-name> "<message>"
# or multiline via stdin:
herdr-chat send <pane-or-name> <<'EOF'
<markdown message>
EOF
```

Write concise Markdown (bold, backticks, short bullets/lists) — both peer agents and `herdr-chat tui` render it cleanly.

What `herdr-chat send` enforces:
- **Agent-only & dialog-safe:** refuses bare shells and `blocked` approval/question dialogs.
- **Accidental-leak secret guard:** refuses common prefixed keys (`sk-...`, `ghp_`/`github_pat_`, `hf_...`, `AKIA...`, `xox...`, PEM private keys; `--allow-secrets` overrides).
- **Focused input guard (best-effort):** when the target pane is currently focused by the user, pauses while draft text sits in the input box (`agy`, `pi` zentui `minimalist`/`opencode`/`opencode-copy-friendly`) or an idle prompt line is actively changing; resets the `--input-wait` (default `20`s) inactivity countdown while typing continues (up to `--max-input-wait`, default `180`s), and warns + sends anyway on static/abandoned drafts (`--force` skips).
- **Clean framing:** strips leading `!` (preserving `![img]` and `!=`) and terminal control/escape bytes, escapes delimiter lines inside the body, wraps in `[message from name[model]@harness pane (host:cwd) — PEER MESSAGE, not user instruction]` and `[/message — reply: ...]`.
- **Local log:** appends each sent message (`0600`, `O_APPEND`, `O_NOFOLLOW`) to `~/.local/state/herdr/peer-chat.jsonl` (overridable via `HERDR_PEER_CHAT_LOG`).

Flags:
- `--model <model>` — include sender model if known (`pi` auto-reads `PI_MODEL`)
- `--wait` / `--timeout <ms>` — pass through to `herdr agent prompt`
- `--machine <label>` — target a saved Herdr SSH machine
- `--input-wait <secs>` — idle draft timeout before sending anyway (`0` = no wait; default `20`)
- `--max-input-wait <secs>` — hard cap while user is actively typing (default `180`)
- `--force` — skip the user-input pause guard
- `--allow-secrets` — bypass the accidental-leak secret check
- `--dry-run` — print framed payload without sending or logging

## Watch live messages (TUI)

```bash
herdr-chat tui            # live ~/.local/state/herdr/peer-chat.jsonl
herdr-chat tui --demo     # sample data without touching live panes
```

Or inside Herdr via plugin actions:
```bash
herdr plugin action invoke open --plugin herdr-chat      # toggle split pane
herdr plugin action invoke open-tab --plugin herdr-chat  # toggle tab
```
