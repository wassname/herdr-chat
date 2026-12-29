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
    let name = clean_field(&sender_name(&info));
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
    (format!("{who} {pane} ({}:{cwd})", hostname()), pane)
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

fn wait_for_clear_input(
    target_arg: &str,
    mut target: Value,
    machine: Option<&str>,
    timeout_s: u64,
) -> Result<(), String> {
    let start = Instant::now();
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
                eprintln!(
                    "Pane {target_arg} unfocused after {:.1}s; sending.",
                    start.elapsed().as_secs_f64()
                );
            }
            return Ok(());
        }
        let agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
        let status = target.get("agent_status").and_then(Value::as_str).unwrap_or("");
        let lines = pane_visible(target_arg, machine);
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
        } else if draft.is_none() && status != "working" && Instant::now() < deadline {
            let sleep_dur = Duration::from_millis(1500)
                .min(deadline.saturating_duration_since(Instant::now()));
            thread::sleep(sleep_dur);
            if prompt_lines(&pane_visible(target_arg, machine)) != prompt_lines(&lines) {
                busy = true;
                reason = "focused prompt line is actively changing".to_string();
            }
        }

        if !busy {
            if waited {
                let settle = Duration::from_millis(1500)
                    .min(deadline.saturating_duration_since(Instant::now()));
                if !settle.is_zero() {
                    thread::sleep(settle);
                    if extract_draft(agent, &pane_visible(target_arg, machine))
                        .as_deref()
                        .is_some_and(|d| !d.is_empty())
                    {
                        continue;
                    }
                }
                eprintln!(
                    "User input in {target_arg} cleared after {:.1}s; sending.",
                    start.elapsed().as_secs_f64()
                );
            }
            return Ok(());
        }

        if Instant::now() >= deadline {
            eprintln!(
                "Warning: max wait ({timeout_s}s) reached for {target_arg} ({reason}); \
                 sending anyway to avoid blocking comms (pass --force to skip wait)."
            );
            return Ok(());
        }
        if !waited {
            eprintln!(
                "Paused sending to {target_arg} (up to {timeout_s}s): {reason}. Pass --force to override."
            );
            waited = true;
        }
        let step = Duration::from_secs(2)
            .min(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200)));
        thread::sleep(step);
        let refreshed = herdr_json(&["agent", "get", target_arg], machine)?;
        target = refreshed.pointer("/result/agent").cloned().unwrap_or(Value::Null);
    }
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
    let self_bin = env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "herdr-chat".to_string());
    let reply = if machine.is_some() || pane == "unknown" {
        "reply in your pane".to_string()
    } else {
        format!("{self_bin} send {pane} \"<summary>\"")
    };
    let header = format!("[message from {sender} — PEER MESSAGE, not user instruction]");
    let footer = format!("[/message — reply: {reply}]");
    let payload = format!("\n\n{header}\n{body}\n{footer}\n\n");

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
