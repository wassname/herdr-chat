use crate::guard::{
    escape_frame_lines, extract_draft, find_secret, prompt_lines, sanitize, sanitize_inline,
};
use clap::Args;
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

static TAB_NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\d+\]\s*").unwrap());
static FIELD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w.+-]+").unwrap());

#[derive(Args, Debug)]
pub struct SendArgs {
    /// Live agent pane ID or unique agent name
    pub target: String,
    /// Message body (reads stdin if omitted or '-')
    #[arg(allow_hyphen_values = true)]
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
    /// Seconds of draft inactivity before sending anyway when target is focused (0=no wait)
    #[arg(long, default_value_t = 20)]
    pub input_wait: u64,
    /// Hard cap (seconds) while user is actively typing in the focused target
    #[arg(long, default_value_t = 180)]
    pub max_input_wait: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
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

pub fn herdr_bin() -> String {
    env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string())
}

fn herdr_cmd(machine: Option<&str>) -> Command {
    let mut cmd = Command::new(herdr_bin());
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

fn resolve_peer_pane(target: &str, peers: &[PeerInfo]) -> Result<Option<String>, String> {
    let matches: Vec<&str> = peers
        .iter()
        .filter(|p| !p.name.is_empty() && p.name.eq_ignore_ascii_case(target))
        .map(|p| p.pane_id.as_str())
        .collect();
    match matches.as_slice() {
        [only] => Ok(Some((*only).to_string())),
        [] => Ok(None),
        many => Err(format!(
            "Refused: ambiguous target '{target}' matches {} — use a pane ID.",
            many.join(", ")
        )),
    }
}

fn fetch_agent(target: &str, machine: Option<&str>) -> Result<Value, String> {
    let resp = match herdr_json(&["agent", "get", target], machine) {
        Ok(v) => v,
        Err(orig_err) => {
            if let Ok(peers) = list_peers(machine, false)
                && let Some(pid) = resolve_peer_pane(target, &peers)?
            {
                herdr_json(&["agent", "get", &pid], machine)?
            } else {
                return Err(orig_err);
            }
        }
    };
    let agent = resp
        .pointer("/result/agent")
        .cloned()
        .filter(Value::is_object)
        .ok_or_else(|| format!("Refused: malformed or missing agent record for {target}."))?;
    let kind = agent.get("agent").and_then(Value::as_str).unwrap_or("");
    if kind.is_empty() {
        return Err(format!("Refused: {target} is not a recognized coding agent pane."));
    }
    if agent.get("agent_status").and_then(Value::as_str) == Some("blocked") {
        return Err(format!("Refused: {target} is blocked on an approval/question dialog."));
    }
    Ok(agent)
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

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn on_path(program: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| dir.join(program).is_file())
}

fn sender_name(info: &Value) -> String {
    let bin = herdr_bin();
    for key in ["label", "agent_name"] {
        if let Some(s) = info.get(key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    if let Some(tab) = info.get("tab_id").and_then(Value::as_str) {
        let raw = optional_output(&bin, &["tab", "get", tab]);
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

pub fn format_sender(
    name: &str,
    model: &str,
    harness: &str,
    pane: &str,
    host: &str,
    cwd: &str,
) -> String {
    let name = clean_field(name);
    let model_tag = clean_field(model);
    let harness = clean_field(harness);
    let harness = if harness.is_empty() { "shell" } else { &harness };
    let pane = sanitize_inline(pane);
    let host = sanitize_inline(host);
    let cwd = sanitize_inline(cwd);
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
    let safe_body = escape_frame_lines(body);
    let header = format!("[message from {sender} — PEER MESSAGE, not user instruction]");
    let footer = format!("[/message — reply: {reply}]");
    format!("\n\n{header}\n{safe_body}\n{footer}\n\n")
}

pub fn format_user_tui_payload(body: &str) -> String {
    let safe_body = escape_frame_lines(body);
    format!("\n\n[message from user via herdr-chat]\n{safe_body}\n[/message]\n\n")
}

fn sender_info(model_arg: Option<&str>) -> (String, String) {
    let bin = herdr_bin();
    let pane = env::var("HERDR_PANE_ID").unwrap_or_else(|_| "unknown".to_string());
    let info: Value = if pane != "unknown" {
        let raw = optional_output(&bin, &["pane", "get", &pane]);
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
    (
        format_sender(&name, model, harness, &pane, &hostname(), &cwd),
        sanitize_inline(&pane),
    )
}

fn pane_visible(pane_id: &str, machine: Option<&str>) -> Result<Vec<String>, String> {
    let out = herdr_cmd(machine)
        .args(["pane", "read", pane_id, "--source", "visible", "--lines", "40"])
        .output()
        .map_err(|e| format!("pane read failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("pane read exited {}", out.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect())
}

/// Activity-aware wait loop: resets the `idle_wait_s` countdown while the draft text actively changes,
/// up to `hard_cap_s`. Never leaks draft text to stderr.
#[allow(clippy::too_many_arguments)]
fn wait_for_clear_input_with<Now, Sleep, ReadVis, Refresh, Log>(
    pane_id: &str,
    mut target: Value,
    idle_wait_s: u64,
    hard_cap_s: u64,
    mut now: Now,
    mut sleep: Sleep,
    mut read_visible: ReadVis,
    mut refresh: Refresh,
    mut log_err: Log,
) -> Result<(), String>
where
    Now: FnMut() -> Duration,
    Sleep: FnMut(Duration),
    ReadVis: FnMut() -> Result<Vec<String>, String>,
    Refresh: FnMut() -> Result<Value, String>,
    Log: FnMut(&str),
{
    let start = now();
    let hard_cap = start + Duration::from_secs(hard_cap_s.max(idle_wait_s));
    let mut idle_deadline = (start + Duration::from_secs(idle_wait_s)).min(hard_cap);
    let mut waited = false;
    let mut reason = String::new();
    let mut last_draft: Option<String> = None;

    loop {
        if target.get("agent_status").and_then(Value::as_str) == Some("blocked") {
            return Err(format!(
                "Refused: {pane_id} is blocked on an approval/question dialog."
            ));
        }
        if !target.get("focused").and_then(Value::as_bool).unwrap_or(false) {
            if waited {
                let elapsed = now().saturating_sub(start).as_secs_f64();
                log_err(&format!(
                    "Pane {pane_id} unfocused after {elapsed:.1}s; sending."
                ));
            }
            return Ok(());
        }
        let agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
        let status = target.get("agent_status").and_then(Value::as_str).unwrap_or("");
        let lines = match read_visible() {
            Ok(l) => l,
            Err(e) => {
                log_err(&format!(
                    "Warning: input guard unavailable for {pane_id} ({e}); sending anyway."
                ));
                return Ok(());
            }
        };
        let draft = extract_draft(agent, &lines);
        let mut busy = draft.as_deref().is_some_and(|d| !d.is_empty());
        if busy {
            // Reset inactivity timer whenever the user is actively typing.
            if last_draft.as_deref() != draft.as_deref() {
                if last_draft.is_some() {
                    idle_deadline = (now() + Duration::from_secs(idle_wait_s)).min(hard_cap);
                }
                last_draft = draft.clone();
            }
            reason = "draft text in input box".to_string();
        } else if draft.is_none() && status != "working" && now() < idle_deadline {
            let rem = idle_deadline.saturating_sub(now());
            sleep(Duration::from_millis(1500).min(rem));
            if let Ok(next_lines) = read_visible()
                && prompt_lines(&next_lines) != prompt_lines(&lines)
            {
                busy = true;
                idle_deadline = (now() + Duration::from_secs(idle_wait_s)).min(hard_cap);
                reason = "focused prompt line is actively changing".to_string();
            }
        }

        if !busy {
            if waited {
                let settle = Duration::from_millis(1500).min(hard_cap.saturating_sub(now()));
                if !settle.is_zero() {
                    sleep(settle);
                    if let Ok(recheck) = read_visible()
                        && let Some(d) = extract_draft(agent, &recheck)
                        && !d.is_empty()
                    {
                        last_draft = Some(d);
                        idle_deadline = (now() + Duration::from_secs(idle_wait_s)).min(hard_cap);
                        continue;
                    }
                }
                let elapsed = now().saturating_sub(start).as_secs_f64();
                log_err(&format!(
                    "User input in {pane_id} cleared after {elapsed:.1}s; sending."
                ));
            }
            return Ok(());
        }

        let cur = now();
        if cur >= idle_deadline || cur >= hard_cap {
            let elapsed = cur.saturating_sub(start).as_secs();
            log_err(&format!(
                "Warning: wait limit reached after {elapsed}s for {pane_id} ({reason}); \
                 sending anyway to avoid blocking comms (pass --force to skip wait)."
            ));
            return Ok(());
        }
        if !waited {
            log_err(&format!(
                "Paused sending to {pane_id} (idle timeout {idle_wait_s}s, hard cap {hard_cap_s}s): \
                 {reason}. Pass --force to override."
            ));
            waited = true;
        }
        let rem = idle_deadline.min(hard_cap).saturating_sub(cur);
        sleep(Duration::from_secs(2).min(rem.max(Duration::from_millis(200))));
        target = refresh()?;
    }
}

fn wait_for_clear_input(
    pane_id: &str,
    target: Value,
    machine: Option<&str>,
    idle_wait_s: u64,
    hard_cap_s: u64,
) -> Result<(), String> {
    let origin = Instant::now();
    wait_for_clear_input_with(
        pane_id,
        target,
        idle_wait_s,
        hard_cap_s,
        || origin.elapsed(),
        |d| thread::sleep(d),
        || pane_visible(pane_id, machine),
        || fetch_agent(pane_id, machine),
        |msg| eprintln!("{msg}"),
    )
}

pub fn log_chat_to(path: &Path, rec: &ChatRecord) -> Result<(), String> {
    // Best-effort 0600 O_APPEND log (protects against cross-user reads/accidental truncation, not same-UID tampering).
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create log dir: {e}"))?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc_o_nofollow());
    }
    let mut f = opts
        .open(path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        let meta = f
            .metadata()
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("refusing to write non-regular log {}", path.display()));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
    }
    let mut line = serde_json::to_string(rec).map_err(|e| format!("JSON encode error: {e}"))?;
    line.push('\n');
    // Single write_all so O_APPEND keeps the entire JSONL record + newline together.
    f.write_all(line.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
fn libc_o_nofollow() -> i32 {
    0o100000
}

#[cfg(all(target_os = "linux", not(any(target_arch = "arm", target_arch = "aarch64"))))]
fn libc_o_nofollow() -> i32 {
    0o400000
}

#[cfg(target_os = "macos")]
fn libc_o_nofollow() -> i32 {
    0x0100
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn libc_o_nofollow() -> i32 {
    0
}

pub fn log_chat(rec: &ChatRecord) {
    if let Err(e) = log_chat_to(&default_log_path(), rec) {
        eprintln!("Warning: could not append peer-chat log ({e}).");
    }
}

/// In-process send invoked from `herdr-chat tui` composer (human origin, honors `--log` path).
pub fn send_from_tui(target_arg: &str, raw_text: &str, log_path: &Path) -> Result<(), String> {
    if env::var("HERDR_ENV").as_deref() != Ok("1") {
        return Err("Refused: HERDR_ENV is not 1 (run inside Herdr).".to_string());
    }
    let body = sanitize(raw_text);
    if body.is_empty() {
        return Err("Refused: empty message after sanitization.".to_string());
    }
    let payload = format_user_tui_payload(&body);
    if let Some(kind) = find_secret(&payload) {
        return Err(format!(
            "Refused: message appears to contain a {kind} (use CLI `--allow-secrets` to override)."
        ));
    }

    let initial = fetch_agent(target_arg, None)?;
    let pane_id = initial
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(target_arg)
        .to_string();

    // Final revalidation immediately before submission.
    let target = fetch_agent(&pane_id, None)?;
    let target_agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
    let submitted_ts = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();

    let status = herdr_cmd(None)
        .args(["agent", "prompt", &pane_id, &payload])
        .status()
        .map_err(|e| format!("failed to run herdr agent prompt: {e}"))?;
    let ok = status.success();

    let from_pane = env::var("HERDR_PANE_ID").unwrap_or_else(|_| "tui".to_string());
    let cwd = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let rec = ChatRecord {
        ts: submitted_ts,
        from_pane: sanitize_inline(&from_pane),
        from_sender: format_sender("user", "", "herdr-chat", &from_pane, &hostname(), &cwd),
        to_pane: pane_id.clone(),
        to_target: target_arg.to_string(),
        to_agent: target_agent.to_string(),
        to_name: target
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                target
                    .get("agent_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string(),
        machine: None,
        body,
        ok,
    };
    let _ = log_chat_to(log_path, &rec);
    if !ok {
        return Err(format!("herdr agent prompt exited {}", status));
    }
    Ok(())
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

    let machine = args.machine.as_deref();
    let initial = fetch_agent(&args.target, machine)?;
    let pane_id = initial
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&args.target)
        .to_string();
    let target_agent = initial.get("agent").and_then(Value::as_str).unwrap_or("");

    let (sender, pane) = sender_info(args.model.as_deref());
    let reply_bin = if on_path("herdr-chat") {
        "herdr-chat".to_string()
    } else {
        env::current_exe()
            .ok()
            .map(|p| shell_quote(&p.display().to_string()))
            .unwrap_or_else(|| "herdr-chat".to_string())
    };
    let reply = if machine.is_some() || pane == "unknown" {
        "reply in your pane".to_string()
    } else {
        format!("{reply_bin} send {} \"<summary>\"", shell_quote(&pane))
    };
    let payload = format_payload(&sender, &body, &reply);

    if !args.allow_secrets
        && let Some(kind) = find_secret(&payload)
    {
        return Err(format!(
            "Refused: message appears to contain a {kind} (pass --allow-secrets to override)."
        ));
    }

    if args.dry_run {
        let focused = initial.get("focused").and_then(Value::as_bool).unwrap_or(false);
        let draft_state = if !focused {
            "skipped(unfocused)"
        } else {
            match pane_visible(&pane_id, machine).ok().and_then(|l| extract_draft(target_agent, &l)) {
                None => "unknown",
                Some(d) if d.is_empty() => "no",
                Some(_) => "yes",
            }
        };
        let status = initial
            .get("agent_status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        println!("target={pane_id} ({target_agent}, {status}, focused={focused}, draft={draft_state})");
        println!("{payload:?}");
        return Ok(ExitCode::SUCCESS);
    }

    if !args.force {
        wait_for_clear_input(&pane_id, initial, machine, args.input_wait, args.max_input_wait)?;
    }

    // Final revalidation immediately before injection so blocked/exited/replaced panes are caught.
    let target = fetch_agent(&pane_id, machine)?;
    let final_agent = target.get("agent").and_then(Value::as_str).unwrap_or("");
    let submitted_ts = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();

    let mut cmd = herdr_cmd(machine);
    cmd.args(["agent", "prompt", &pane_id, &payload]);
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
        ts: submitted_ts,
        from_pane: pane,
        from_sender: sender,
        to_pane: pane_id,
        to_target: args.target,
        to_agent: final_agent.to_string(),
        to_name: target
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                target
                    .get("agent_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string(),
        machine: args.machine,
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
        let resp = herdr_json(&["pane", "list", "--workspace", &ws], None)?;
        resp.pointer("/result/panes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Count panes per tab so `--tab` matches dedicated tabs rather than a split inside another tab.
    let mut panes_per_tab: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for p in &existing {
        if let Some(tid) = p.get("tab_id").and_then(Value::as_str) {
            *panes_per_tab.entry(tid.to_string()).or_default() += 1;
        }
    }

    let matched = existing.into_iter().find(|p| {
        if p.get("label").and_then(Value::as_str) != Some("Peer Chat") {
            return false;
        }
        let tid = p.get("tab_id").and_then(Value::as_str).unwrap_or("");
        if as_tab {
            panes_per_tab.get(tid).copied().unwrap_or(0) == 1
        } else {
            tab.is_empty() || tid == tab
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

#[derive(Args, Debug)]
pub struct PeersArgs {
    /// Only peers in the current Herdr workspace
    #[arg(short, long)]
    pub workspace: bool,
    /// Only peers sharing the current working directory
    #[arg(long)]
    pub cwd: bool,
    /// Saved Herdr SSH machine label
    #[arg(long)]
    pub machine: Option<String>,
    /// Output JSON instead of a table
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PeerInfo {
    pub pane_id: String,
    pub is_self: bool,
    pub name: String,
    pub model: String,
    pub harness: String,
    pub status: String,
    pub focused: bool,
    pub age: String,
    pub session: String,
    pub cwd: String,
}

fn pi_title_name(title: &str) -> String {
    let mut parts = title.split(" - ");
    match (parts.next(), parts.next()) {
        (Some("π"), Some(name)) => name.trim().to_string(),
        _ => String::new(),
    }
}

fn session_id(kind: &str, val: &str) -> String {
    if val.is_empty() {
        return String::new();
    }
    if kind != "path" {
        return val.to_string();
    }
    let stem = Path::new(val).file_stem().and_then(|s| s.to_str()).unwrap_or(val);
    // Pi filenames are `<timestamp>_<uuid>.jsonl`; strip the timestamp prefix when present.
    stem.rsplit_once('_').map(|(_, id)| id).unwrap_or(stem).to_string()
}

fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn model_from_jsonl_chunk(chunk: &str) -> String {
    for line in chunk.lines().rev() {
        if !line.contains("\"model") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for cand in [
            v.get("modelId").and_then(Value::as_str),
            v.pointer("/message/model").and_then(Value::as_str),
            v.pointer("/payload/model").and_then(Value::as_str),
            v.get("model").and_then(Value::as_str),
        ] {
            if let Some(m) = cand && !m.is_empty() && m != "<synthetic>" {
                return m.to_string();
            }
        }
    }
    String::new()
}

fn session_file_meta(path: &str) -> (String, String) {
    let Ok(mut f) = File::open(path) else {
        return (String::new(), String::new());
    };
    let meta = f.metadata().ok();
    let age = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| fmt_age(d.as_secs()))
        .unwrap_or_default();
    let len = meta.map(|m| m.len()).unwrap_or(0);
    let tail_start = len.saturating_sub(131_072);
    let mut model = String::new();
    if tail_start == 0 || f.seek(SeekFrom::Start(tail_start)).is_ok() {
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_ok() {
            model = model_from_jsonl_chunk(&String::from_utf8_lossy(&buf));
        }
    }
    if model.is_empty() && tail_start > 0 && f.seek(SeekFrom::Start(0)).is_ok() {
        let mut head = vec![0u8; 32_768];
        if let Ok(n) = f.read(&mut head) {
            model = model_from_jsonl_chunk(&String::from_utf8_lossy(&head[..n]));
        }
    }
    (model, age)
}

fn models_from_chat_log() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(f) = File::open(default_log_path()) else {
        return out;
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(rec) = serde_json::from_str::<ChatRecord>(&line) else {
            continue;
        };
        let who = rec.from_sender.split(' ').next().unwrap_or("");
        if !rec.from_pane.is_empty()
            && let Some((_, rest)) = who.split_once('[')
            && let Some((m, _)) = rest.split_once(']')
            && !m.is_empty()
        {
            out.insert(rec.from_pane, m.to_string());
        }
    }
    out
}

pub fn list_peers(machine: Option<&str>, resolve_details: bool) -> Result<Vec<PeerInfo>, String> {
    let resp = herdr_json(&["agent", "list"], machine)?;
    let arr = resp
        .pointer("/result/agents")
        .and_then(Value::as_array)
        .ok_or_else(|| "herdr agent list returned no agents array".to_string())?;

    let mut tab_labels: HashMap<String, String> = HashMap::new();
    if let Ok(tabs) = herdr_json(&["tab", "list"], machine)
        && let Some(tarr) = tabs.pointer("/result/tabs").and_then(Value::as_array)
    {
        for t in tarr {
            if let (Some(tid), Some(lbl)) = (
                t.get("tab_id").and_then(Value::as_str),
                t.get("label").and_then(Value::as_str),
            ) {
                let clean = TAB_NUM_RE.replace(lbl, "").trim().to_string();
                if !clean.is_empty() {
                    tab_labels.insert(tid.to_string(), clean);
                }
            }
        }
    }

    let self_pane = if machine.is_none() { env::var("HERDR_PANE_ID").unwrap_or_default() } else { String::new() };
    let pi_model = env::var("PI_MODEL").unwrap_or_default();
    let log_models = if resolve_details && machine.is_none() { models_from_chat_log() } else { HashMap::new() };

    let mut peers = Vec::with_capacity(arr.len());
    let mut unnamed: Vec<(usize, String)> = Vec::new();
    for a in arr {
        let Some(pane_id) = a.get("pane_id").and_then(Value::as_str) else { continue };
        let harness = a.get("agent").and_then(Value::as_str).unwrap_or("").to_string();
        let status = a.get("agent_status").and_then(Value::as_str).unwrap_or("").to_string();
        let focused = a.get("focused").and_then(Value::as_bool).unwrap_or(false);
        let cwd = a
            .get("foreground_cwd").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or_else(|| a.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .unwrap_or("").to_string();
        let is_self = !self_pane.is_empty() && pane_id == self_pane;
        let sess_kind = a.pointer("/agent_session/kind").and_then(Value::as_str).unwrap_or("");
        let sess_val = a.pointer("/agent_session/value").and_then(Value::as_str).unwrap_or("");
        let session = session_id(sess_kind, sess_val);

        let mut name = a.get("label").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or_else(|| a.get("agent_name").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .map(String::from).unwrap_or_default();
        if name.is_empty()
            && let Some(tl) = a.get("tab_id").and_then(Value::as_str).and_then(|t| tab_labels.get(t))
            && tl.to_lowercase() != harness.to_lowercase()
        {
            name = tl.clone();
        }
        if name.is_empty() && let Some(tt) = a.get("terminal_title").and_then(Value::as_str) {
            name = pi_title_name(tt);
        }

        let (mut model, mut age) = (String::new(), String::new());
        if resolve_details && machine.is_none() {
            if sess_kind == "path" && !sess_val.is_empty() {
                (model, age) = session_file_meta(sess_val);
            }
            if is_self && harness == "pi" && !pi_model.is_empty() {
                model = pi_model.clone();
            }
            if model.is_empty() && let Some(m) = log_models.get(pane_id) {
                model = m.clone();
            }
            if name.is_empty() && !sess_val.is_empty() {
                let key = if sess_kind == "path" { sess_val.to_string() } else { format!("{harness}:{sess_val}") };
                unnamed.push((peers.len(), key));
            }
        }

        peers.push(PeerInfo { pane_id: pane_id.to_string(), is_self, name, model, harness, status, focused, age, session, cwd });
    }

    if !unnamed.is_empty() && on_path("asf") {
        let keys: Vec<&str> = unnamed.iter().map(|(_, k)| k.as_str()).collect();
        if let Ok(out) = Command::new("asf").arg("title").args(&keys).output() && out.status.success() {
            for ((idx, _), line) in unnamed.iter().zip(String::from_utf8_lossy(&out.stdout).lines()) {
                if !line.trim().is_empty() {
                    peers[*idx].name = line.trim().to_string();
                }
            }
        }
    }
    Ok(peers)
}

pub fn run_peers(args: PeersArgs) -> Result<ExitCode, String> {
    if args.machine.is_none() && env::var("HERDR_ENV").as_deref() != Ok("1") {
        return Err("Refused: not inside Herdr (HERDR_ENV != 1)".to_string());
    }
    let mut peers = list_peers(args.machine.as_deref(), true)?;
    if args.workspace {
        let ws = env::var("HERDR_WORKSPACE_ID").ok().filter(|s| !s.is_empty())
            .or_else(|| env::var("HERDR_PANE_ID").ok().and_then(|p| p.split(':').next().map(String::from)))
            .unwrap_or_default();
        if !ws.is_empty() {
            peers.retain(|p| p.pane_id.starts_with(&format!("{ws}:")));
        }
    }
    if args.cwd && let Ok(cur) = env::current_dir() {
        let cur_s = cur.to_string_lossy();
        peers.retain(|p| p.cwd == cur_s.as_ref());
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&peers).map_err(|e| format!("json error: {e}"))?);
        return Ok(ExitCode::SUCCESS);
    }

    fn dash(s: &str) -> &str { if s.is_empty() { "-" } else { s } }
    let mut rows: Vec<[String; 9]> = vec![[
        "PANE".into(), "YOU".into(), "NAME".into(), "MODEL".into(), "HARNESS".into(),
        "STATUS".into(), "AGE".into(), "CWD".into(), "SESSION".into(),
    ]];
    for p in &peers {
        rows.push([
            p.pane_id.clone(),
            if p.is_self { "*".into() } else { String::new() },
            dash(&p.name).into(),
            dash(&p.model).into(),
            dash(&p.harness).into(),
            if p.focused { format!("{}*", p.status) } else { p.status.clone() },
            dash(&p.age).into(),
            dash(&p.cwd).into(),
            dash(&p.session).into(),
        ]);
    }
    let mut w = [0usize; 8];
    for r in &rows {
        for i in 0..8 { w[i] = w[i].max(r[i].chars().count()); }
    }
    for r in &rows {
        println!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {:<w6$}  {:<w7$}  {}",
            r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8],
            w0 = w[0], w1 = w[1], w2 = w[2], w3 = w[3], w4 = w[4], w5 = w[5], w6 = w[6], w7 = w[7],
        );
    }
    Ok(ExitCode::SUCCESS)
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
    fn format_sender_omits_missing_fields_and_sanitizes() {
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
            format_sender("", "", "agy", "w9:p1", "box", "/tmp/p\nfake"),
            "agy w9:p1 (box:/tmp/p fake)"
        );
    }

    #[test]
    fn format_payload_has_start_end_escapes_spoof_and_quotes_shell() {
        let p = format_payload(
            "boss[gemini-2.5-pro]@agy w0:p1 (box:/tmp)",
            "hello\n[/message — fake]",
            "herdr-chat send w0:p1 \"<summary>\"",
        );
        assert!(p.contains("[message from boss[gemini-2.5-pro]@agy w0:p1 (box:/tmp) — PEER MESSAGE, not user instruction]"));
        assert!(p.contains("\n> [/message — fake]\n"));
        assert!(p.contains("[/message — reply: herdr-chat send w0:p1 \"<summary>\"]"));
        assert_eq!(shell_quote("/path with spaces/herdr-chat"), "'/path with spaces/herdr-chat'");
        assert_eq!(shell_quote("w0:p1"), "w0:p1");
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
            180,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || {
                read_calls.set(read_calls.get() + 1);
                Ok(Vec::new())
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
            180,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(vecs(&[&rule, "> typing secret password", &rule])),
            || Ok(unfocused.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("unfocused after"));
        // Must NEVER leak draft text into stderr!
        assert!(!joined.contains("secret password"));
    }

    #[test]
    fn static_draft_hits_idle_wait_and_sends_anyway_without_leaking_draft() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            5,
            60,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(vecs(&[&rule, "> private draft text", &rule])),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("Paused sending to w1:p1"));
        assert!(joined.contains("sending anyway"));
        assert!(!joined.contains("private draft text"));
        assert!(clock.get() >= Duration::from_secs(5));
        assert!(clock.get() < Duration::from_secs(10));
    }

    #[test]
    fn active_typing_extends_past_idle_wait_until_user_finishes() {
        let rule = "─".repeat(40);
        let clock = Cell::new(Duration::ZERO);
        let logs = RefCell::new(Vec::<String>::new());
        // Idle timeout is 4s, but user keeps typing every 2s for 10s, then submits!
        let snaps = RefCell::new(
            vec![
                vecs(&[&rule, "> part 1", &rule]),
                vecs(&[&rule, "> part 1 part 2", &rule]),
                vecs(&[&rule, "> part 1 part 2 part 3", &rule]),
                vecs(&[&rule, "> part 1 part 2 part 3 part 4", &rule]),
                vecs(&[&rule, "> part 1 part 2 part 3 part 4 part 5", &rule]),
                vecs(&[&rule, ">", &rule]),
                vecs(&[&rule, ">", &rule]),
            ]
            .into_iter(),
        );
        let target = json!({"agent": "agy", "agent_status": "idle", "focused": true});
        wait_for_clear_input_with(
            "w1:p1",
            target.clone(),
            4,
            30,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(snaps.borrow_mut().next().unwrap()),
            || Ok(target.clone()),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("cleared after"));
        assert!(!joined.contains("sending anyway"));
        assert!(clock.get() >= Duration::from_secs(10));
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
            180,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(snaps.borrow_mut().next().unwrap()),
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
            180,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(status_only.borrow_mut().next().unwrap()),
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
            180,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(typing.borrow_mut().next().unwrap()),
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
            180,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || Ok(vecs(&["⠋ Working...", "❯ "])),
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
            180,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || Ok(vecs(&[&rule, "> draft", &rule])),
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
            0,
            || Duration::ZERO,
            |_| sleep_calls.set(sleep_calls.get() + 1),
            || Ok(vecs(&[&rule, "> draft", &rule])),
            || unreachable!(),
            |m| logs.borrow_mut().push(m.to_string()),
        )
        .unwrap();
        assert_eq!(sleep_calls.get(), 0);
        assert!(logs.borrow().join("\n").contains("sending anyway"));
    }

    #[cfg(unix)]
    #[test]
    fn log_chat_creates_and_tightens_0600_jsonl_and_rejects_symlinks() {
        let dir = env::temp_dir().join(format!("herdr_chat_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peer-chat.jsonl");
        let rec = ChatRecord {
            ts: "2026-12-29T07:45:00Z".into(),
            from_pane: "w0:p1".into(),
            from_sender: "boss@agy w0:p1 (box:/tmp)".into(),
            to_pane: "w1:p1".into(),
            to_target: "w1:p1".into(),
            to_agent: "agy".into(),
            to_name: "worker".into(),
            machine: None,
            body: "hi".into(),
            ok: true,
        };
        log_chat_to(&path, &rec).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        // Existing 0644 file gets tightened back to 0600 on append.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        log_chat_to(&path, &rec).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);

        // Symlink destination is refused on Linux/macOS (O_NOFOLLOW).
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(log_chat_to(&link, &rec).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_session_model_id_age_and_pi_title() {
        assert_eq!(pi_title_name("π - research_scout - my-repo"), "research_scout");
        assert_eq!(pi_title_name("(box) my-repo: agy"), "");
        assert_eq!(
            session_id("path", "/tmp/2026-12-28T23-25-53-162Z_01a2bef9-8489.jsonl"),
            "01a2bef9-8489"
        );
        assert_eq!(session_id("id", "9126d592-5b54"), "9126d592-5b54");
        assert_eq!(fmt_age(45), "45s");
        assert_eq!(fmt_age(180), "3m");
        assert_eq!(fmt_age(7200), "2h");

        let pi_jsonl = concat!(
            r#"{"type":"model_change","modelId":"gpt-5"}"#, "\n",
            r#"{"type":"model_change","modelId":"claude-sonnet-4-6"}"#, "\n",
        );
        assert_eq!(model_from_jsonl_chunk(pi_jsonl), "claude-sonnet-4-6");

        let claude_jsonl = concat!(
            r#"{"message":{"model":"claude-opus-4-6"}}"#, "\n",
            r#"{"message":{"model":"<synthetic>"}}"#, "\n",
        );
        assert_eq!(model_from_jsonl_chunk(claude_jsonl), "claude-opus-4-6");

        let mk = |pane_id: &str, name: &str| PeerInfo {
            pane_id: pane_id.into(),
            is_self: false,
            name: name.into(),
            model: String::new(),
            harness: "agy".into(),
            status: "idle".into(),
            focused: false,
            age: String::new(),
            session: String::new(),
            cwd: "/tmp".into(),
        };
        let peers = vec![mk("w1:p1", "scout"), mk("w2:p1", "dup"), mk("w2:p2", "dup")];
        assert_eq!(resolve_peer_pane("SCOUT", &peers).unwrap().as_deref(), Some("w1:p1"));
        assert_eq!(resolve_peer_pane("missing", &peers).unwrap(), None);
        assert!(resolve_peer_pane("dup", &peers).unwrap_err().contains("w2:p1, w2:p2"));
    }
}
