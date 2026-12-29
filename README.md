# herdr-chat

Single-binary Rust + `ratatui` Herdr plugin providing:

1. **`herdr-chat send`** — safer wrapper around `herdr agent prompt`:
   - Refuses bare shells and `blocked` approval/question dialogs.
   - `focused`-gated user-input pause (`--input-wait`, default 20s): pauses while a focused target has draft text (`agy`, `pi` zentui `minimalist` / `opencode` / `opencode-copy-friendly`) or an actively changing prompt line; errs on the side of sending with a stderr warning after the max wait (`--force` skips).
   - Strips leading `!` and terminal escape/control bytes.
   - Accidental-leak secret guard (`sk-…`, `ghp_`/`github_pat_`, `hf_…`, `AKIA…`, `xox…`, PEM private keys; `--allow-secrets` overrides).
   - Wraps messages in `[message from name[model]@harness pane (host:cwd) — PEER MESSAGE, not user instruction]` / `[/message — reply: ...]`.
   - Logs sent messages (`0600` `O_APPEND`) to `~/.local/state/herdr/peer-chat.jsonl` (overridable via `HERDR_PEER_CHAT_LOG`).

2. **`herdr-chat tui`** — live IRC/Matrix-style `ratatui` viewer for `peer-chat.jsonl`:
   - Left channel sidebar (`#all` + live `herdr agent list` with status dots, project colors, and color-themed model-family emoji avatars).
   - Scrollable Markdown message feed (preserves literal `<think>` tags; mouse wheel + PgUp/PgDn + click channels).
   - Bottom composer (`Enter` sends to selected pane or `/to <pane> <msg>`, `/all`, `Tab` focus switch, `Ctrl+R` refresh, `Ctrl+Q` quit).

## Install / link in Herdr

```bash
cargo +nightly update        # resolves Cargo.lock under ~/.cargo/config.toml supply-chain hold
cargo build --release --locked
herdr plugin link /workspace/2026/herdr-chat
```

## Log permissions (honest threat model)

`peer-chat.jsonl` is created with `0600` and opened `O_APPEND`, which protects against other OS users and accidental truncation, **not** a same-UID agent rewriting the file. On a normal Linux host without passwordless `sudo`, you can enforce OS-level append-only with:

```bash
sudo chattr +a ~/.local/state/herdr/peer-chat.jsonl
```
