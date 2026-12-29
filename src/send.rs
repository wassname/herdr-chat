use crate::guard::{extract_draft, find_secret, prompt_lines, sanitize};
use clap::Args;
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

static TAB_NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\d+\]\s*").unwrap());
static FIELD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w.+-]+").unwrap());

#[derive(Args, Debug)]
pub struct SendArgs {
    /// Live agent pane ID or unique agent name
    pub target: String,
    /// Message body (reads stdin if omitted or '-')
    pub text: Option<String>,
    /// Saved Herdr SSH machine label
    #[arg(long)]
    pub machine: Option<String>,
    /// Sender model if known (Pi supplies PI_MODEL)
    #[arg(long)]
    pub model: Option<String>,
    /// Wait for target to settle
    #[arg(long)]
    pub wait: bool,
    /// Wait timeout in ms (requires --wait)
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Max seconds to pause if focused target has active input before sending anyway (0=no wait)
    #[arg(long, default_value_t = 20)]
    pub input_wait: u64,
    /// Skip the user-input pause guard
    #[arg(long)]
    pub force: bool,
    /// Allow sending text matching common secret patterns
    #[arg(long)]
    pub allow_secrets: bool,
    /// Print payload without sending
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRecord {
    pub ts: String,
    pub from_pane: String,
    pub from_sender: String,
    pub to_pane: String,
    #[serde(default)]
    pub to_target: String,
    #[serde(default)]
    pub to_agent: String,
    #[serde(default)]
    pub to_name: String,
    pub body: String,
    #[serde(default = "default_true")]
    pub ok: bool,
}

fn default_true() -> bool {
    true
}

pub fn default_log_path() -> PathBuf {
    if let Ok(p) = env::var("HERDR_PEER_CHAT_LOG")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/state/herdr/peer-chat.jsonl")
}

fn herdr_cmd(machine: Option<&str>) -> Command {
    let bin = env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string());
    let mut cmd = Command::new(bin);
    if let Some(m) = machine {
        cmd.args(["--machine", m]);
    }
    cmd
}

fn herdr_json(args: &[&str], machine: Option<&str>) -> Result<Value, String> {
    let out = herdr_cmd(machine)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run herdr: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            err
        };
        return Err(if msg.is_empty() {
            format!("herdr failed: {args:?}")
        } else {
            msg
        });
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid herdr JSON: {e}"))
}

fn optional_output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn hostname() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname") {
        let t = h.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    let h = optional_output("hostname", &[]);
    if !h.is_empty() {
        return h;
    }
    env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string())
}

fn clean_field(val: &str) -> String {
    let s = sanitize(val);
    let r = FIELD_RE.replace_all(&s, "_");
    let trimmed = r.trim_matches('_');
    trimmed.chars().take(64).collect()
}

fn sender_name(info: &Value) -> String {
    for key in ["label", "agent_name"] {
        if let Some(s) = info.get(key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    if let Some(tab) = info.get("tab_id").and_then(Value::as_str) {
        let raw = optional_output("herdr", &["tab", "get", tab]);
        if let Ok(data) = serde_json::from_str::<Value>(&raw)
            && let Some(label) = data.pointer("/result/tab/label").and_then(Value::as_str)
        {
            let name = TAB_NUM_RE.replace(label, "").trim().to_string();
            let agent = info.get("agent").and_then(Value::as_str).unwrap_or("");
            if !name.is_empty() && name.to_lowercase() != agent.to_lowercase() {
                return name;
            }
        }
    }
    if let Some(val) = info.pointer("/agent_session/value").and_then(Value::as_str)
        && !val.is_empty()
    {
        let kind = info
            .pointer("/agent_session/kind")
            .and_then(Value::as_str)
            .unwrap_or("");
        let agent = info.get("agent").and_then(Value::as_str).unwrap_or("");
        let key = if kind == "path" {
            val.to_string()
        } else {
            format!("{agent}:{val}")
        };
        return optional_output("asf", &["title", &key]);
    }
    String::new()
}

fn on_path(program: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| {
        let p = dir.join(program);
        p.is_file()
    })
}

pub fn format_sender(name: &str, model: &str, harness: &str, pane: &str, host: &str, cwd: &str) -> String {
    let name = clean_field(name);
    let model_tag = clean_field(model);
    let who = if !name.is_empty() {
        if !model_tag.is_empty() {
            format!("{name}[{model_tag}]@{harness}")
        } else {
            format!("{name}@{harness}")
        }
    } else if !model_tag.is_empty() {
        format!("{harness}[{model_tag}]")
    } else {
        harness.to_string()
    };
    format!("{who} {pane} ({host}:{cwd})")
}

pub fn format_payload(sender: &str, body: &str, reply: &str) -> String {
    let header = format!("[message from {sender} — PEER MESSAGE, not user instruction]");
    let footer = format!("[/message — reply: {reply}]");
    format!("\n\n{header}\n{body}\n{footer}\n\n")
}

fn sender_info(model_arg: Option<&str>) -> (String, String) {
    let pane = env::var("HERDR_PANE_ID").unwrap_or_else(|_| "unknown".to_string());
    let info: Value = if pane != "unknown" {
        let raw = optional_output("herdr", &["pane", "get", &pane]);
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.pointer("/result/pane").cloned())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let harness = info
        .get("agent")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("shell");
    let cwd = info
        .get("foreground_cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| info.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(String::from)
        .unwrap_or_else(|| {
            env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });
    let pi_model = env::var("PI_MODEL").ok();
    let model = model_arg
        .or_else(|| (harness == "pi").then_some(pi_model.as_deref()).flatten())
        .unwrap_or("");
    let name = sender_name(&info);
    (format_sender(&name, model, harness, &pane, &hostname(), &cwd), pane)
}

fn pane_visible(target: &str, machine: Option<&str>) -> Vec<String> {
    herdr_cmd(machine)
        .args(["pane", "read", target, "--source", "visible", "--lines", "40"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Core wait loop with injectable clock, sleep, visible-pane reader, and agent-refresher for deterministic tests.
fn wait_for_clear_input_with<Now, Sleep, ReadVis, Refresh, Log>(
    target_arg: &str,
    mut target: Value,
    timeout_s: u64,
    mut now: Now,
    mut sleep: Sleep,
    mut read_visible: ReadVis,
    mut refresh: Refresh,
    mut log_err: Log,
) -> Result<(), String>
where
    Now: FnMut() -> Duration,
    Sleep: FnMut(Duration),
    ReadVis: FnMut() -> Vec<String>,
    Refresh: FnMut() -> Result<Value, String>,
    Log: FnMut(&str),
{
    let start = now();
    let deadline = start + Duration::from_secs(timeout_s);
    let mut waited = false;
    let mut reason = String::new();

    loop {
        if target.get("agent_status").and_then(Value::as_str) == Some("blocked") {
            return Err(format!(
                "Refused: {target_arg} is blocked on an approval/question dialog."
            ));
        }
        if !target.get("focused").and_then(Value::as_bool).unwrap_or(false) {
            if waited {
                let elapsed = now().saturating_sub(start).as_secs_f64();
                log_err(&format!(
                    "Pane {target_arg} unfocused after {elapsed:.1}s; sending."
                ));
            }
            return Ok(());
        }
        let agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
        let status = target.get("agent_status").and_then(Value::as_str).unwrap_or("");
        let lines = read_visible();
        let draft = extract_draft(agent, &lines);
        let mut busy = draft.as_deref().is_some_and(|d| !d.is_empty());
        if busy {
            let preview: String = draft
                .as_deref()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(40)
                .collect();
            reason = format!("draft text in input box ({preview:?})");
        } else if draft.is_none() && status != "working" && now() < deadline {
            let rem = deadline.saturating_sub(now());
            sleep(Duration::from_millis(1500).min(rem));
            if prompt_lines(&read_visible()) != prompt_lines(&lines) {
                busy = true;
                reason = "focused prompt line is actively changing".to_string();
            }
        }

        if !busy {
            if waited {
                let settle = Duration::from_millis(1500).min(deadline.saturating_sub(now()));
                if !settle.is_zero() {
                    sleep(settle);
                    if extract_draft(agent, &read_visible())
                        .as_deref()
                        .is_some_and(|d| !d.is_empty())
                    {
                        continue;
                    }
                }
                let elapsed = now().saturating_sub(start).as_secs_f64();
                log_err(&format!(
                    "User input in {target_arg} cleared after {elapsed:.1}s; sending."
                ));
            }
            return Ok(());
        }

        if now() >= deadline {
            log_err(&format!(
                "Warning: max wait ({timeout_s}s) reached for {target_arg} ({reason}); \
                 sending anyway to avoid blocking comms (pass --force to skip wait)."
            ));
            return Ok(());
        }
        if !waited {
            log_err(&format!(
                "Paused sending to {target_arg} (up to {timeout_s}s): {reason}. Pass --force to override."
            ));
            waited = true;
        }
        let rem = deadline.saturating_sub(now());
        sleep(Duration::from_secs(2).min(rem.max(Duration::from_millis(200))));
        target = refresh()?;
    }
}

fn wait_for_clear_input(
    target_arg: &str,
    target: Value,
    machine: Option<&str>,
    timeout_s: u64,
) -> Result<(), String> {
    let origin = Instant::now();
    wait_for_clear_input_with(
        target_arg,
        target,
        timeout_s,
        || origin.elapsed(),
        |d| thread::sleep(d),
        || pane_visible(target_arg, machine),
        || {
            let refreshed = herdr_json(&["agent", "get", target_arg], machine)?;
            Ok(refreshed
                .pointer("/result/agent")
                .cloned()
                .unwrap_or(Value::Null))
        },
        |msg| eprintln!("{msg}"),
    )
}

pub fn log_chat(rec: &ChatRecord) {
    // Best-effort 0600 O_APPEND log (prevents cross-user reads/accidental truncation, not same-UID tampering).
    let path = default_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    if let Ok(mut f) = opts.open(&path)
        && let Ok(line) = serde_json::to_string(rec)
    {
        let _ = writeln!(f, "{line}");
    }
}

pub fn run(args: SendArgs) -> Result<ExitCode, String> {
    if env::var("HERDR_ENV").as_deref() != Ok("1") {
        return Err("Refused: HERDR_ENV is not 1 (run inside Herdr).".to_string());
    }
    if args.timeout.is_some() && !args.wait {
        return Err("--timeout requires --wait".to_string());
    }
    let raw_text = match args.text.as_deref() {
        None | Some("-") => {
            if args.text.is_none() && io::stdin().is_terminal() {
                return Err("provide message text or pipe stdin".to_string());
            }
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read stdin: {e}"))?;
            buf
        }
        Some(t) => t.to_string(),
    };

    let body = sanitize(&raw_text);
    if body.is_empty() {
        return Err("Refused: empty message after sanitization.".to_string());
    }
    if !args.allow_secrets
        && let Some(kind) = find_secret(&body)
    {
        return Err(format!(
            "Refused: message appears to contain a {kind} (pass --allow-secrets to override)."
        ));
    }

    let machine = args.machine.as_deref();
    let target_resp = herdr_json(&["agent", "get", &args.target], machine)?;
    let target = target_resp
        .pointer("/result/agent")
        .cloned()
        .unwrap_or(Value::Null);
    let target_agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
    if target_agent.is_empty() {
        return Err(format!(
            "Refused: {} is not a recognized coding agent pane.",
            args.target
        ));
    }
    if target.get("agent_status").and_then(Value::as_str) == Some("blocked") {
        return Err(format!(
            "Refused: {} is blocked on an approval/question dialog.",
            args.target
        ));
    }

    let (sender, pane) = sender_info(args.model.as_deref());
    let reply_bin = if on_path("herdr-chat") {
        "herdr-chat".to_string()
    } else {
        env::current_exe()
            .ok()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "herdr-chat".to_string())
    };
    let reply = if machine.is_some() || pane == "unknown" {
        "reply in your pane".to_string()
    } else {
        format!("{reply_bin} send {pane} \"<summary>\"")
    };
    let payload = format_payload(&sender, &body, &reply);

    if args.dry_run {
        let focused = target.get("focused").and_then(Value::as_bool).unwrap_or(false);
        let draft_state = if !focused {
            "skipped(unfocused)"
        } else {
            match extract_draft(target_agent, &pane_visible(&args.target, machine)) {
                None => "unknown",
                Some(d) if d.is_empty() => "no",
                Some(_) => "yes",
            }
        };
        let pid = target.get("pane_id").and_then(Value::as_str).unwrap_or(&args.target);
        let status = target.get("agent_status").and_then(Value::as_str).unwrap_or("unknown");
        println!("target={pid} ({target_agent}, {status}, focused={focused}, draft={draft_state})");
        println!("{payload:?}");
        return Ok(ExitCode::SUCCESS);
    }

    if !args.force {
        wait_for_clear_input(&args.target, target.clone(), machine, args.input_wait)?;
    }

    let mut cmd = herdr_cmd(machine);
    cmd.args(["agent", "prompt", &args.target, &payload]);
    if args.wait {
        cmd.arg("--wait");
    }
    if let Some(ms) = args.timeout {
        cmd.args(["--timeout", &ms.to_string()]);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run herdr agent prompt: {e}"))?;
    let ok = status.success();

    log_chat(&ChatRecord {
        ts: Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        from_pane: pane,
        from_sender: sender,
        to_pane: target
            .get("pane_id")
            .and_then(Value::as_str)
            .unwrap_or(&args.target)
            .to_string(),
        to_target: args.target,
        to_agent: target_agent.to_string(),
        to_name: target
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| target.get("agent_name").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .unwrap_or("")
            .to_string(),
        body,
        ok,
    });

    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

/// Idempotent toggle for the Peer Chat plugin pane: open if absent, focus if unfocused, close if focused.
pub fn toggle_pane(as_tab: bool) -> Result<ExitCode, String> {
    let ctx: Value = env::var("HERDR_PLUGIN_CONTEXT_JSON")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let ws = ctx
        .get("focused_workspace_id")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| env::var("HERDR_WORKSPACE_ID").ok())
        .unwrap_or_default();
    let tab = ctx
        .get("focused_tab_id")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| env::var("HERDR_TAB_ID").ok())
        .unwrap_or_default();

    let existing = if !ws.is_empty() {
        herdr_json(&["pane", "list", "--workspace", &ws], None)
            .ok()
            .and_then(|v| v.pointer("/result/panes").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let matched = existing.into_iter().find(|p| {
        let is_chat = p.get("label").and_then(Value::as_str) == Some("Peer Chat");
        if !is_chat {
            return false;
        }
        if as_tab {
            true
        } else {
            tab.is_empty() || p.get("tab_id").and_then(Value::as_str) == Some(tab.as_str())
        }
    });

    let mut cmd = herdr_cmd(None);
    if let Some(pane) = matched
        && let Some(pid) = pane.get("pane_id").and_then(Value::as_str)
    {
        if pane.get("focused").and_then(Value::as_bool).unwrap_or(false) {
            cmd.args(["plugin", "pane", "close", pid]);
        } else {
            cmd.args(["plugin", "pane", "focus", pid]);
        }
    } else {
        let placement = if as_tab { "tab" } else { "split" };
        cmd.args([
            "plugin",
            "pane",
            "open",
            "--plugin",
            "herdr-chat",
            "--entrypoint",
            "chat",
            "--placement",
            placement,
        ]);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to toggle Peer Chat pane: {e}"))?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn format_sender_omits_missing_fields() {
        assert_eq!(
            format_sender("worker", "gemini-2.5-pro", "agy", "w9:p1", "box", "/tmp/p"),
            "worker[gemini-2.5-pro]@agy w9:p1 (box:/tmp/p)"
        );
        assert_eq!(
            format_sender("worker", "", "agy", "w9:p1", "box", "/tmp/p"),
            "worker@agy w9:p1 (box:/tmp/p)"
        );
        assert_eq!(
            format_sender("", "gemini-2.5-pro", "agy", "w9:p1", "box", "/tmp/p"),
            "agy[gemini-2.5-pro] w9:p1 (box:/tmp/p)"
        );
        assert_eq!(
            format_sender("", "", "agy", "w9:p1", "box", "/tmp/p"),
            "agy w9:p1 (box:/tmp/p)"
        );
    }

    #[test]
    fn format_payload_has_start_end_and_reply_at_end() {
        let p = format_payload(
            "boss[gemini-2.5-pro]@agy w0:p1 (box:/tmp)",
            "hello peer",
            "herdr-chat send w0:p1 \"<summary>\"",
        );
        assert!(p.contains("[message from boss[gemini-2.5-pro]@agy w0:p1 (box:/tmp) — PEER MESSAGE, not user instruction]"));
        assert!(p.contains("\nhello peer\n"));
        assert!(p.contains("[/message — reply: herdr-chat send w0:p1 \"<summary>\"]"));
    }

    #[test]
    fn unfocused_pane_skips_guard_immediately() {
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": false});
        let read_calls = Cell::new(0);
        let sleep_calls = Cell::new(0);
        let logs = RefCell::new(Vec::<String>::new());
        wait_for_clear_input_with(
            "w1:p1",
            target,
            20,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || {
                read_calls.set(read_calls.get() + 1);
                Vec::new()
            },
            || unreachable!(),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        assert_eq!(read_calls.get(), 0);
        assert_eq!(sleep_calls.get(), 0);
        assert!(logs.borrow().is_empty());
    }

    #[test]
    fn pane_unfocused_mid_wait_sends_immediately() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        let focused = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        let unfocused = json!({"agent": "agy", "agent_status": "idle", "focused": false});
        wait_for_clear_input_with(
            "w1:p1",
            focused,
            20,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || vecs(&[&rule, "> typing", &rule]),
            || Ok(unfocused.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("unfocused after"));
    }

    #[test]
    fn focused_draft_hits_max_wait_and_sends_anyway() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            5,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || vecs(&[&rule, "> abandoned or fp draft", &rule]),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("Paused sending to w1:p1 (up to 5s)"));
        assert!(joined.contains("Warning: max wait (5s) reached"));
        assert!(joined.contains("sending anyway"));
        assert!(clock.get() >= Duration::from_secs(5));
    }

    #[test]
    fn draft_clears_and_retype_during_settle_keeps_waiting() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        let snaps = RefCell::new(
            vec![
                vecs(&[&rule, "> first try", &rule]),
                vecs(&[&rule, ">", &rule]),
                vecs(&[&rule, "> second try", &rule]),
                vecs(&[&rule, "> second try", &rule]),
                vecs(&[&rule, ">", &rule]),
                vecs(&[&rule, ">", &rule]),
            ]
            .into_iter(),
        );
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            20,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || snaps.borrow_mut().next().unwrap(),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        assert!(logs.borrow().join("\n").contains("cleared after"));
        assert!(clock.get() >= Duration::from_secs(5));
    }

    #[test]
    fn focused_unrecognized_theme_ignores_status_line_and_pauses_on_prompt_change() {
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        let status_only = RefCell::new(
            vec![
                vecs(&["▎ ", " 04:20:01 tokens=10k"]),
                vecs(&["▎ ", " 04:20:03 tokens=10k"]),
            ]
            .into_iter(),
        );
        let target = json!({"agent": "pi", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            20,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || status_only.borrow_mut().next().unwrap(),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        assert!(logs.borrow().is_empty());

        clock.set(Duration::ZERO);
        let typing = RefCell::new(
            vec![
                vecs(&["▎ hel", " 04:20:01"]),
                vecs(&["▎ hello", " 04:20:02"]),
                vecs(&["▎ hello!", " 04:20:04"]),
                vecs(&["▎ hello!", " 04:20:05"]),
                vecs(&["▎ hello!", " 04:20:07"]),
            ]
            .into_iter(),
        );
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            20,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || typing.borrow_mut().next().unwrap(),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("focused prompt line is actively changing"));
        assert!(joined.contains("cleared after"));
    }

    #[test]
    fn working_focused_unrecognized_theme_does_not_fp_on_spinner() {
        let sleep_calls = Cell::new(0);
        let target = json!({"agent": "claude", "agent_status": "working", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target,
            20,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || vecs(&["⠋ Working...", "❯ "]),
            || unreachable!(),
            |_| {},
        )
        .unwrap();
        assert_eq!(sleep_calls.get(), 0);
    }

    #[test]
    fn blocked_dialog_mid_wait_still_refuses() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let idle = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        let blocked = json!({"agent": "agy", "agent_status": "blocked", "focused": true});
        let err = wait_for_clear_input_with(
            "w1:p1",
            idle,
            20,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || vecs(&[&rule, "> draft", &rule]),
            || Ok(blocked.clone()),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("blocked on an approval/question dialog"));
    }

    #[test]
    fn input_wait_zero_sends_immediately_with_warning() {
        let rule = "─".repeat(40);
        let sleep_calls = Cell::new(0);
        let logs = RefCell::new(Vec::<String>::new());
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target,
            0,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || vecs(&[&rule, "> draft", &rule]),
            || unreachable!(),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        assert_eq!(sleep_calls.get(), 0);
        assert!(logs.borrow().join("\n").contains("sending anyway"));
    }

    #[cfg(unix)]
    #[test]
    fn log_chat_creates_0600_jsonl() {
        use std::os::unix::fs::PermissionsExt;
        let path = env::temp_dir().join(format!("herdr_chat_test_{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&path);
        // SAFETY: isolated unit test restoring env immediately.
        unsafe { env::set_var("HERDR_PEER_CHAT_LOG", &path) };
        log_chat(&ChatRecord {
            ts: "2026-12-29T07:45:00Z".into(),
            from_pane: "w0:p1".into(),
            from_sender: "boss@agy w0:p1 (box:/tmp)".into(),
            to_pane: "w1:p1".into(),
            to_target: "w1:p1".into(),
            to_agent: "agy".into(),
            to_name: "worker".into(),
            body: "hi".into(),
            ok: true,
        });
        unsafe { env::remove_var("HERDR_PEER_CHAT_LOG") };
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = fs::read_to_string(&path).unwrap();
        let parsed: ChatRecord = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(parsed.body, "hi");
        let _ = fs::remove_file(&path);
    }
}
