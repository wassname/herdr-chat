use crate::send::{ChatRecord, default_log_path, herdr_bin, send_from_tui};
use jiff::Timestamp;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;
use unicode_width::UnicodeWidthStr;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?[A-Za-z][A-Za-z0-9_-]*(?:\s[^>\n]*)?>").unwrap());

/// Escape raw `<tag>` tokens ONLY outside fenced code blocks and inline backticks
/// so `<think>` stays visible while `` `Vec<String>` `` is untouched.
fn escape_html_outside_code(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut in_fence = false;
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        // Split line into alternating plain / inline-code segments by backtick runs.
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut plain_start = 0;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let tick_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let tick_len = i - tick_start;
                // Find matching closing backtick run of exact length.
                let mut j = i;
                let mut close_end = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let cs = j;
                        while j < bytes.len() && bytes[j] == b'`' {
                            j += 1;
                        }
                        if j - cs == tick_len {
                            close_end = Some(j);
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                if let Some(end) = close_end {
                    let plain = &line[plain_start..tick_start];
                    out.push_str(&HTML_TAG_RE.replace_all(plain, |c: &regex::Captures| {
                        format!("\\{}", &c[0])
                    }));
                    out.push_str(&line[tick_start..end]);
                    i = end;
                    plain_start = end;
                }
            } else {
                i += 1;
            }
        }
        let tail = &line[plain_start..];
        out.push_str(&HTML_TAG_RE.replace_all(tail, |c: &regex::Captures| {
            format!("\\{}", &c[0])
        }));
    }
    out
}

/// Render Markdown via `tui-markdown`, preserving literal `<think>` without corrupting code spans.
fn render_markdown(input: &str, indent: &str) -> Vec<Line<'static>> {
    let escaped = escape_html_outside_code(input);
    tui_markdown::from_str(&escaped)
        .lines
        .into_iter()
        .map(|l| {
            let mut spans = Vec::with_capacity(l.spans.len() + 1);
            if !indent.is_empty() {
                spans.push(Span::raw(indent.to_string()));
            }
            spans.extend(
                l.spans
                    .into_iter()
                    .map(|s| Span::styled(s.content.into_owned(), s.style)),
            );
            Line::from(spans)
        })
        .collect()
}

const PALETTE: &[Color] = &[
    Color::Cyan,
    Color::Green,
    Color::Yellow,
    Color::Magenta,
    Color::LightBlue,
    Color::LightCyan,
    Color::LightGreen,
    Color::Rgb(255, 165, 0),
];

const GOOGLE_AVATARS: &[&str] = &["💎", "💠", "🫧", "🧊", "🌊", "🌀", "🐋", "🧿"];
const ANTHROPIC_AVATARS: &[&str] = &["🦊", "🧡", "🍁", "🍂", "🎃", "🦁", "🐅", "🍯"];
const OPENAI_AVATARS: &[&str] = &["🐢", "🍀", "🌿", "🦖", "🐸", "🦎", "🌵", "🦜"];
const OTHER_AVATARS: &[&str] = &["🔮", "🍇", "👾", "🦄", "🐙", "🪐", "🦋", "🪻"];

fn fnv1a(s: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as usize
}

fn model_family(model: &str, harness: &str) -> &'static str {
    let m = model.to_lowercase();
    let h = harness.to_lowercase();
    if ["gemini", "gemma"]
        .iter()
        .any(|k| m.contains(k))
        || (m.is_empty() && (h == "agy" || h == "gemini"))
    {
        return "google";
    }
    if ["claude", "opus", "sonnet", "haiku", "anthropic"]
        .iter()
        .any(|k| m.contains(k))
        || (m.is_empty() && h == "claude")
    {
        return "anthropic";
    }
    if ["gpt", "codex", "openai", "o1", "o3", "o4"]
        .iter()
        .any(|k| m.contains(k))
        || (m.is_empty() && h == "codex")
    {
        return "openai";
    }
    "other"
}

fn avatar(pane_id: &str, family: &str) -> &'static str {
    let pool = match family {
        "google" => GOOGLE_AVATARS,
        "anthropic" => ANTHROPIC_AVATARS,
        "openai" => OPENAI_AVATARS,
        _ => OTHER_AVATARS,
    };
    pool[fnv1a(pane_id) % pool.len()]
}

fn project_color(project: &str) -> Color {
    PALETTE[fnv1a(if project.is_empty() { "?" } else { project }) % PALETTE.len()]
}

fn status_icon(status: &str) -> (&'static str, Color) {
    match status {
        "idle" => ("●", Color::Green),
        "done" => ("●", Color::Cyan),
        "working" => ("◐", Color::Yellow),
        "blocked" => ("▲", Color::Red),
        _ => ("○", Color::White),
    }
}

fn format_local_time(ts: &str) -> String {
    if let Ok(t) = ts.parse::<Timestamp>() {
        return t
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%H:%M:%S")
            .to_string();
    }
    ts.get(11..19).unwrap_or("??:??:??").to_string()
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

/// Return (display_name, dim_meta, model, harness, project).
fn parse_sender(rec: &ChatRecord) -> (String, String, String, String, String) {
    let pane = if rec.from_pane.is_empty() { "?" } else { &rec.from_pane };
    let raw = rec.from_sender.as_str();
    let mut project = String::new();
    if let Some(pos) = raw.rfind('(')
        && raw.ends_with(')')
    {
        let inside = &raw[pos + 1..raw.len() - 1];
        let cwd = inside.split_once(':').map(|(_, c)| c).unwrap_or(inside);
        project = basename(cwd);
    }
    let who = raw.split(' ').next().unwrap_or("");
    if who.is_empty() {
        return (pane.to_string(), String::new(), String::new(), String::new(), project);
    }
    if who.contains('@') && !who.contains(':') {
        let (left, harness) = who.rsplit_once('@').unwrap();
        if let Some(inner) = left.strip_suffix(']')
            && let Some((name, model)) = inner.split_once('[')
        {
            return (
                name.to_string(),
                format!("[{model}]@{harness} ({pane})"),
                model.to_string(),
                harness.to_string(),
                project,
            );
        }
        return (
            left.to_string(),
            format!("@{harness} ({pane})"),
            String::new(),
            harness.to_string(),
            project,
        );
    }
    if let Some((prefix, rest)) = who.split_once(':') {
        let name = rest.split('@').next().unwrap_or(rest);
        if let Some((harness, model)) = prefix.split_once('/') {
            return (
                name.to_string(),
                format!("[{model}]@{harness} ({pane})"),
                model.to_string(),
                harness.to_string(),
                project,
            );
        }
        return (
            name.to_string(),
            format!("@{prefix} ({pane})"),
            String::new(),
            prefix.to_string(),
            project,
        );
    }
    // Nameless new format: harness[model]
    if !who.contains('@')
        && !who.contains(':')
        && let Some(inner) = who.strip_suffix(']')
        && let Some((harness, model)) = inner.split_once('[')
    {
        return (
            harness.to_string(),
            format!("[{model}] ({pane})"),
            model.to_string(),
            harness.to_string(),
            project,
        );
    }
    (who.to_string(), format!("({pane})"), String::new(), String::new(), project)
}

fn split_target(rec: &ChatRecord, names: &HashMap<String, String>) -> (String, String) {
    let pane = if !rec.to_pane.is_empty() {
        rec.to_pane.as_str()
    } else if !rec.to_target.is_empty() {
        rec.to_target.as_str()
    } else {
        "?"
    };
    let name = if !rec.to_name.is_empty() {
        rec.to_name.as_str()
    } else {
        names.get(pane).map(String::as_str).unwrap_or("")
    };
    if !name.is_empty() {
        let meta = if !rec.to_agent.is_empty() && rec.to_agent != name {
            format!("@{} ({pane})", rec.to_agent)
        } else {
            format!("({pane})")
        };
        (name.to_string(), meta)
    } else if !rec.to_agent.is_empty() {
        (rec.to_agent.clone(), format!("({pane})"))
    } else {
        (pane.to_string(), String::new())
    }
}

#[derive(Clone, Debug)]
struct AgentInfo {
    pane_id: String,
    agent: String,
    status: String,
    label: String,
    cwd: String,
}

fn list_herdr_agents() -> Option<Vec<AgentInfo>> {
    if env::var("HERDR_ENV").as_deref() != Ok("1") {
        return Some(Vec::new());
    }
    let out = Command::new(herdr_bin()).args(["agent", "list"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val = serde_json::from_slice::<Value>(&out.stdout).ok()?;
    let arr = val.pointer("/result/agents")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|a| {
                let pane_id = a.get("pane_id")?.as_str()?.to_string();
                let label = a
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        a.get("agent_name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("")
                    .to_string();
                let cwd = a
                    .get("foreground_cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| a.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()))
                    .unwrap_or("")
                    .to_string();
                Some(AgentInfo {
                    pane_id,
                    agent: a.get("agent").and_then(Value::as_str).unwrap_or("").to_string(),
                    status: a
                        .get("agent_status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    label,
                    cwd,
                })
            })
            .collect(),
    )
}

fn demo_data() -> (Vec<AgentInfo>, Vec<ChatRecord>) {
    let agents = vec![
        AgentInfo {
            pane_id: "w1:p1".into(),
            agent: "pi".into(),
            status: "working".into(),
            label: "planner".into(),
            cwd: "/projects/api-service".into(),
        },
        AgentInfo {
            pane_id: "w1:p2".into(),
            agent: "agy".into(),
            status: "done".into(),
            label: "worker".into(),
            cwd: "/projects/api-service".into(),
        },
        AgentInfo {
            pane_id: "w2:p1".into(),
            agent: "claude".into(),
            status: "idle".into(),
            label: "reviewer".into(),
            cwd: "/projects/web-client".into(),
        },
    ];
    let now = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    let records = vec![
        ChatRecord {
            ts: now.clone(),
            from_pane: "w1:p1".into(),
            from_sender: "planner[gemini-2.5-pro]@pi w1:p1 (devbox:/projects/api-service)".into(),
            to_pane: "w1:p2".into(),
            to_target: "w1:p2".into(),
            to_agent: "agy".into(),
            to_name: "worker".into(),
            machine: None,
            body: "Check **retry backoff** in `src/client.rs` (preserve `<think>` logs) before running integration tests.".into(),
            ok: true,
        },
        ChatRecord {
            ts: now,
            from_pane: "w2:p1".into(),
            from_sender: "reviewer[claude-sonnet]@claude w2:p1 (devbox:/projects/web-client)".into(),
            to_pane: "w1:p1".into(),
            to_target: "w1:p1".into(),
            to_agent: "pi".into(),
            to_name: "planner".into(),
            machine: None,
            body: "- Schema diff looks clean\n- Ready to merge once `worker` finishes the test pass.".into(),
            ok: true,
        },
    ];
    (agents, records)
}

#[derive(PartialEq, Eq)]
enum Focus {
    Composer,
    Channels,
    Search,
}

struct App {
    log_path: PathBuf,
    demo: bool,
    file_pos: u64,
    #[cfg(unix)]
    file_id: Option<(u64, u64)>,
    records: Vec<ChatRecord>,
    agents: Vec<AgentInfo>,
    agent_names: HashMap<String, String>,
    agent_projects: HashMap<String, String>,
    agent_families: HashMap<String, String>,
    channel_ids: Vec<String>,
    list_state: ListState,
    focus: Focus,
    sidebar_open: bool,
    search_open: bool,
    search: Input,
    input: Input,
    scroll: usize,
    follow_tail: bool,
    needs_clear: bool,
    explicit_expand: HashMap<usize, bool>,
    expand_all: bool,
    body_cache_w: usize,
    body_cache: HashMap<usize, Vec<Line<'static>>>,
    row_to_record: Vec<Option<usize>>,
    status_msg: Option<(String, Instant)>,
    sidebar_area: Rect,
    sidebar_toggle_area: Rect,
    search_area: Rect,
    log_area: Rect,
    composer_area: Rect,
    send_tx: mpsc::Sender<(String, Result<(), String>)>,
    send_rx: mpsc::Receiver<(String, Result<(), String>)>,
}

fn wrap_line(line: Line<'static>, max_w: usize, cont_indent: &str) -> Vec<Line<'static>> {
    let cont_w = cont_indent.width();
    let max_w = max_w.max(cont_w + 4);
    let total_w: usize = line.spans.iter().map(|s| s.content.width()).sum();
    if total_w <= max_w {
        return vec![line];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;
    let flush = |out: &mut Vec<Line<'static>>, cur: &mut Vec<Span<'static>>, cur_w: &mut usize| {
        out.push(Line::from(std::mem::take(cur)));
        if !cont_indent.is_empty() {
            cur.push(Span::raw(cont_indent.to_string()));
            *cur_w = cont_w;
        } else {
            *cur_w = 0;
        }
    };
    for span in line.spans {
        let style = span.style;
        let mut word = String::new();
        for ch in span.content.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch.is_whitespace() {
                if !word.is_empty() {
                    let ww = word.width();
                    if cur_w > cont_w && cur_w + ww > max_w {
                        flush(&mut out, &mut cur, &mut cur_w);
                    }
                    cur.push(Span::styled(std::mem::take(&mut word), style));
                    cur_w += ww;
                }
                if cur_w + cw > max_w {
                    flush(&mut out, &mut cur, &mut cur_w);
                } else if cur_w > cont_w || out.is_empty() {
                    cur.push(Span::styled(ch.to_string(), style));
                    cur_w += cw;
                }
            } else {
                word.push(ch);
                if word.width() >= max_w - cont_w {
                    if cur_w > cont_w {
                        flush(&mut out, &mut cur, &mut cur_w);
                    }
                    let ww = word.width();
                    cur.push(Span::styled(std::mem::take(&mut word), style));
                    cur_w += ww;
                }
            }
        }
        if !word.is_empty() {
            let ww = word.width();
            if cur_w > cont_w && cur_w + ww > max_w {
                flush(&mut out, &mut cur, &mut cur_w);
            }
            cur.push(Span::styled(word, style));
            cur_w += ww;
        }
    }
    if cur_w > cont_w || (out.is_empty() && !cur.is_empty()) {
        out.push(Line::from(cur));
    }
    if out.is_empty() {
        out.push(Line::default());
    }
    out
}

impl App {
    fn new(log_path: PathBuf, demo: bool) -> Self {
        let (send_tx, send_rx) = mpsc::channel();
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        let mut app = Self {
            log_path,
            demo,
            file_pos: 0,
            #[cfg(unix)]
            file_id: None,
            records: Vec::new(),
            agents: Vec::new(),
            agent_names: HashMap::new(),
            agent_projects: HashMap::new(),
            agent_families: HashMap::new(),
            channel_ids: vec!["#all".to_string()],
            list_state,
            focus: Focus::Composer,
            sidebar_open: true,
            search_open: false,
            search: Input::default(),
            input: Input::default(),
            scroll: 0,
            follow_tail: true,
            needs_clear: false,
            explicit_expand: HashMap::new(),
            expand_all: false,
            body_cache_w: 0,
            body_cache: HashMap::new(),
            row_to_record: Vec::new(),
            status_msg: None,
            sidebar_area: Rect::default(),
            sidebar_toggle_area: Rect::default(),
            search_area: Rect::default(),
            log_area: Rect::default(),
            composer_area: Rect::default(),
            send_tx,
            send_rx,
        };
        if demo {
            let (agents, records) = demo_data();
            app.agents = agents;
            for r in &records {
                app.learn_from_record(r);
            }
            app.records = records;
            app.rebuild_channels();
        } else {
            app.refresh_agents();
            app.poll_log();
        }
        app
    }

    fn current_channel(&self) -> &str {
        self.list_state
            .selected()
            .and_then(|i| self.channel_ids.get(i))
            .map(String::as_str)
            .unwrap_or("#all")
    }

    fn learn_from_record(&mut self, rec: &ChatRecord) {
        if !rec.from_pane.is_empty() {
            let (nm, _, model, harness, proj) = parse_sender(rec);
            if !nm.is_empty() && nm != rec.from_pane {
                self.agent_names.insert(rec.from_pane.clone(), nm);
            }
            if !proj.is_empty() {
                self.agent_projects.insert(rec.from_pane.clone(), proj);
            }
            let fam = model_family(&model, &harness);
            if !model.is_empty() || !self.agent_families.contains_key(&rec.from_pane) {
                self.agent_families.insert(rec.from_pane.clone(), fam.to_string());
            }
        }
        if !rec.to_pane.is_empty()
            && !self.agent_families.contains_key(&rec.to_pane)
            && !rec.to_agent.is_empty()
        {
            self.agent_families.insert(
                rec.to_pane.clone(),
                model_family("", &rec.to_agent).to_string(),
            );
        }
    }

    fn refresh_agents(&mut self) {
        if !self.demo
            && let Some(agents) = list_herdr_agents()
        {
            self.agents = agents;
        }
        self.rebuild_channels();
    }

    fn rebuild_channels(&mut self) {
        let prev = self.current_channel().to_string();
        let mut ids = vec!["#all".to_string()];
        for a in &self.agents {
            if !ids.contains(&a.pane_id) {
                ids.push(a.pane_id.clone());
            }
            let proj = basename(&a.cwd);
            if !proj.is_empty() {
                self.agent_projects.insert(a.pane_id.clone(), proj.clone());
            }
            self.agent_families
                .entry(a.pane_id.clone())
                .or_insert_with(|| model_family("", &a.agent).to_string());
            if !a.label.is_empty() {
                self.agent_names.insert(a.pane_id.clone(), a.label.clone());
            } else if !self.agent_names.contains_key(&a.pane_id) && !proj.is_empty() {
                self.agent_names.insert(a.pane_id.clone(), proj);
            }
        }
        let idx = ids.iter().position(|id| id == &prev).unwrap_or(0);
        self.channel_ids = ids;
        self.list_state.select(Some(idx));
    }

    fn poll_log(&mut self) {
        if self.demo || !self.log_path.exists() {
            return;
        }
        let Ok(meta) = self.log_path.metadata() else {
            return;
        };
        let len = meta.len();
        #[cfg(unix)]
        let rotated = {
            let cur_id = (meta.dev(), meta.ino());
            let r = self.file_id.is_some_and(|prev| prev != cur_id);
            self.file_id = Some(cur_id);
            r
        };
        #[cfg(not(unix))]
        let rotated = false;

        if rotated || len < self.file_pos {
            self.file_pos = 0;
            self.records.clear();
            self.explicit_expand.clear();
            self.body_cache.clear();
            self.needs_clear = true;
        }
        if len == self.file_pos {
            return;
        }
        let Ok(mut f) = File::open(&self.log_path) else {
            return;
        };
        if f.seek(SeekFrom::Start(self.file_pos)).is_err() {
            return;
        }
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        let mut committed = self.file_pos;
        let mut added = false;
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            // Wait for trailing newline so a half-written EOF record is never skipped or lost.
            if !line.ends_with('\n') {
                break;
            }
            committed += n as u64;
            let trimmed = line.trim();
            if !trimmed.is_empty()
                && let Ok(rec) = serde_json::from_str::<ChatRecord>(trimmed)
            {
                self.learn_from_record(&rec);
                self.records.push(rec);
                added = true;
            }
            line.clear();
        }
        self.file_pos = committed;
        if added {
            self.rebuild_channels();
        }
    }

    fn matches_channel(&self, rec: &ChatRecord) -> bool {
        let ch = self.current_channel();
        if ch != "#all" && rec.from_pane != ch && rec.to_pane != ch && rec.to_target != ch {
            return false;
        }
        let q = self.search.value().trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let from_name = self.agent_names.get(&rec.from_pane).map(String::as_str).unwrap_or("");
        let to_name = self.agent_names.get(&rec.to_pane).map(String::as_str).unwrap_or("");
        [
            rec.body.as_str(),
            rec.from_sender.as_str(),
            rec.from_pane.as_str(),
            rec.to_pane.as_str(),
            rec.to_target.as_str(),
            rec.to_name.as_str(),
            rec.to_agent.as_str(),
            from_name,
            to_name,
        ]
        .iter()
        .any(|field| field.to_lowercase().contains(&q))
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open && self.focus == Focus::Channels {
            self.focus = Focus::Composer;
        }
        self.needs_clear = true;
    }

    fn build_log_lines(&mut self, inner_w: usize) -> Vec<(Option<usize>, Line<'static>)> {
        const COLLAPSE_AT: usize = 6;
        const PREVIEW_ROWS: usize = 4;
        if self.body_cache_w != inner_w {
            self.body_cache.clear();
            self.body_cache_w = inner_w;
        }
        let mut lines: Vec<(Option<usize>, Line<'static>)> = Vec::new();
        let matching_idxs: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter_map(|(i, rec)| self.matches_channel(rec).then_some(i))
            .collect();
        let last_match_idx = matching_idxs.last().copied();
        let matched = matching_idxs.len();
        for idx in matching_idxs {
            let rec = &self.records[idx];
            let ts = format_local_time(&rec.ts);
            let from_pane = if rec.from_pane.is_empty() { "?" } else { &rec.from_pane };
            let to_pane = if !rec.to_pane.is_empty() {
                &rec.to_pane
            } else if !rec.to_target.is_empty() {
                &rec.to_target
            } else {
                "?"
            };
            let (frm_name, frm_meta, model, harness, frm_proj) = parse_sender(rec);
            let (to_name, to_meta) = split_target(rec, &self.agent_names);
            let frm_fam = if !model.is_empty() {
                model_family(&model, &harness)
            } else {
                self.agent_families
                    .get(from_pane)
                    .map(String::as_str)
                    .unwrap_or_else(|| model_family("", &harness))
            };
            let to_fam = self
                .agent_families
                .get(to_pane)
                .map(String::as_str)
                .unwrap_or_else(|| model_family("", &rec.to_agent));
            let frm_col = project_color(if !frm_proj.is_empty() {
                &frm_proj
            } else {
                self.agent_projects
                    .get(from_pane)
                    .map(String::as_str)
                    .unwrap_or(from_pane)
            });
            let to_col = project_color(
                self.agent_projects
                    .get(to_pane)
                    .map(String::as_str)
                    .unwrap_or(to_pane),
            );

            let mut hdr = vec![
                Span::styled(format!("[{ts}] "), Style::default().fg(Color::DarkGray)),
                Span::raw(format!("{} ", avatar(from_pane, frm_fam))),
                Span::styled(
                    frm_name,
                    Style::default().fg(frm_col).add_modifier(Modifier::BOLD),
                ),
            ];
            if !frm_meta.is_empty() {
                hdr.push(Span::styled(
                    format!(" {frm_meta}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            hdr.push(Span::styled(" → ", Style::default().fg(Color::DarkGray)));
            hdr.push(Span::raw(format!("{} ", avatar(to_pane, to_fam))));
            hdr.push(Span::styled(
                to_name,
                Style::default().fg(to_col).add_modifier(Modifier::BOLD),
            ));
            if !to_meta.is_empty() {
                hdr.push(Span::styled(
                    format!(" {to_meta}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            if !rec.ok {
                hdr.push(Span::styled(
                    " [FAILED]",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            let body_ref = rec.body.trim().to_string();
            let wrapped_body = self
                .body_cache
                .entry(idx)
                .or_insert_with(|| {
                    render_markdown(&body_ref, "  ")
                        .into_iter()
                        .flat_map(|l| wrap_line(l, inner_w, "  "))
                        .collect()
                })
                .clone();
            let collapsible = wrapped_body.len() > COLLAPSE_AT;
            let default_expanded = self.expand_all || Some(idx) == last_match_idx;
            let is_expanded = self
                .explicit_expand
                .get(&idx)
                .copied()
                .unwrap_or(default_expanded);
            let owner = collapsible.then_some(idx);

            for hl in wrap_line(Line::from(hdr), inner_w, "") {
                lines.push((owner, hl));
            }
            if collapsible && !is_expanded {
                let hidden = wrapped_body.len() - PREVIEW_ROWS;
                for l in wrapped_body.into_iter().take(PREVIEW_ROWS) {
                    lines.push((owner, l));
                }
                lines.push((
                    owner,
                    Line::from(Span::styled(
                        format!("  ▸ +{hidden} more lines (click to expand)"),
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
                    )),
                ));
            } else {
                for l in wrapped_body {
                    lines.push((owner, l));
                }
                if collapsible {
                    lines.push((
                        owner,
                        Line::from(Span::styled(
                            "  ▾ collapse (click)",
                            Style::default().fg(Color::DarkGray),
                        )),
                    ));
                }
            }
            lines.push((None, Line::default()));
        }
        if matched == 0 {
            let empty_msg = if !self.search.value().trim().is_empty() {
                format!(
                    "No messages matching {:?} (press Esc to clear filter).",
                    self.search.value().trim()
                )
            } else {
                format!(
                    "Listening on {} (no messages yet). Click a pane or type `/to <pane> <msg>`.",
                    self.log_path.display()
                )
            };
            lines.push((
                None,
                Line::from(Span::styled(empty_msg, Style::default().fg(Color::DarkGray))),
            ));
        }
        lines
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn submit_input(&mut self) {
        let raw = self.input.value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        if raw == "/all" {
            self.input.reset();
            self.list_state.select(Some(0));
            self.follow_tail = true;
            self.needs_clear = true;
            return;
        }
        if let Some(q) = raw.strip_prefix("/find ").or_else(|| raw.strip_prefix("/search ")) {
            self.input.reset();
            self.search = Input::from(q.trim());
            self.search_open = true;
            self.follow_tail = true;
            self.needs_clear = true;
            return;
        }
        if raw == "/find" || raw == "/search" {
            self.input.reset();
            self.search_open = true;
            self.focus = Focus::Search;
            return;
        }
        let (target, msg) = if let Some(rest) = raw.strip_prefix("/to ") {
            let mut parts = rest.trim().splitn(2, char::is_whitespace);
            let Some(t) = parts.next().filter(|s| !s.is_empty()) else {
                self.set_status("Usage: /to <pane-or-name> <message>");
                return;
            };
            let Some(m) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                self.set_status("Usage: /to <pane-or-name> <message>");
                return;
            };
            (t.to_string(), m.to_string())
        } else if self.current_channel() != "#all" {
            (self.current_channel().to_string(), raw.clone())
        } else {
            self.set_status("Select a pane on the left or use `/to <pane> <message>`");
            return;
        };

        self.input.reset();
        if self.demo {
            self.records.push(ChatRecord {
                ts: Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
                from_pane: "tui".into(),
                from_sender: "user@herdr-chat tui (local:demo)".into(),
                to_pane: target.clone(),
                to_target: target,
                to_agent: "demo".into(),
                to_name: String::new(),
                machine: None,
                body: msg,
                ok: true,
            });
            self.follow_tail = true;
            return;
        }

        let tx = self.send_tx.clone();
        let log_path = self.log_path.clone();
        let original = raw;
        self.set_status(format!("Sending to {target}..."));
        thread::spawn(move || {
            let res = send_from_tui(&target, &msg, &log_path);
            let _ = tx.send((original, res));
        });
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('q') | KeyCode::Char('c') => return true,
                KeyCode::Char('r') => {
                    self.refresh_agents();
                    self.poll_log();
                    self.needs_clear = true;
                    self.set_status("Refreshed");
                    return false;
                }
                KeyCode::Char('f') => {
                    self.search_open = true;
                    self.focus = Focus::Search;
                    self.needs_clear = true;
                    return false;
                }
                KeyCode::Char('b') | KeyCode::Char('o') => {
                    self.toggle_sidebar();
                    return false;
                }
                KeyCode::Char('t') => {
                    self.expand_all = !self.expand_all;
                    self.explicit_expand.clear();
                    self.needs_clear = true;
                    self.set_status(if self.expand_all {
                        "Expanded all messages"
                    } else {
                        "Collapsed older long messages"
                    });
                    return false;
                }
                _ => {}
            }
        }
        if key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('b')) {
            self.toggle_sidebar();
            return false;
        }
        match key.code {
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Composer if self.sidebar_open => Focus::Channels,
                    Focus::Composer if self.search_open => Focus::Search,
                    Focus::Channels if self.search_open => Focus::Search,
                    Focus::Channels => Focus::Composer,
                    Focus::Search => Focus::Composer,
                    _ => Focus::Composer,
                };
            }
            KeyCode::PageUp => {
                self.follow_tail = false;
                self.scroll = self.scroll.saturating_sub(10);
                self.needs_clear = true;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10);
                self.needs_clear = true;
            }
            _ if self.focus == Focus::Search => match key.code {
                KeyCode::Esc => {
                    self.search.reset();
                    self.search_open = false;
                    self.focus = Focus::Composer;
                    self.follow_tail = true;
                    self.needs_clear = true;
                }
                KeyCode::Enter => {
                    self.focus = Focus::Composer;
                    self.follow_tail = true;
                }
                _ => {
                    self.search.handle_event(&Event::Key(key));
                    self.follow_tail = true;
                    self.needs_clear = true;
                }
            },
            _ if self.focus == Focus::Channels => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return true,
                KeyCode::Char('/') => {
                    self.search_open = true;
                    self.focus = Focus::Search;
                    self.needs_clear = true;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    let i = self.list_state.selected().unwrap_or(0).saturating_sub(1);
                    self.list_state.select(Some(i));
                    self.follow_tail = true;
                    self.needs_clear = true;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = self.channel_ids.len().saturating_sub(1);
                    let i = (self.list_state.selected().unwrap_or(0) + 1).min(max);
                    self.list_state.select(Some(i));
                    self.follow_tail = true;
                    self.needs_clear = true;
                }
                KeyCode::Enter => {
                    self.focus = Focus::Composer;
                }
                _ => {}
            },
            _ => match key.code {
                KeyCode::Esc if self.search_open => {
                    self.search.reset();
                    self.search_open = false;
                    self.follow_tail = true;
                    self.needs_clear = true;
                }
                KeyCode::Enter => self.submit_input(),
                _ => {
                    self.input.handle_event(&Event::Key(key));
                }
            },
        }
        false
    }

    fn handle_mouse(&mut self, kind: MouseEventKind, col: u16, row: u16) {
        let inside = |r: Rect| col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height;
        match kind {
            MouseEventKind::ScrollUp if inside(self.log_area) => {
                self.follow_tail = false;
                self.scroll = self.scroll.saturating_sub(3);
                self.needs_clear = true;
            }
            MouseEventKind::ScrollDown if inside(self.log_area) => {
                self.scroll = self.scroll.saturating_add(3);
                self.needs_clear = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if inside(self.sidebar_toggle_area) {
                    self.toggle_sidebar();
                } else if inside(self.sidebar_area)
                    && row > self.sidebar_area.y
                    && row + 1 < self.sidebar_area.y + self.sidebar_area.height
                {
                    let idx = self.list_state.offset() + usize::from(row - self.sidebar_area.y - 1);
                    if idx < self.channel_ids.len() {
                        self.list_state.select(Some(idx));
                        self.follow_tail = true;
                        self.needs_clear = true;
                    }
                } else if self.search_open && inside(self.search_area) {
                    self.focus = Focus::Search;
                } else if inside(self.log_area)
                    && row > self.log_area.y
                    && row + 1 < self.log_area.y + self.log_area.height
                {
                    let visual_row = self.scroll + usize::from(row - self.log_area.y - 1);
                    if let Some(Some(rec_idx)) = self.row_to_record.get(visual_row).copied() {
                        let last_match = self
                            .records
                            .iter()
                            .enumerate()
                            .rev()
                            .find(|(_, r)| self.matches_channel(r))
                            .map(|(i, _)| i);
                        let default_exp = self.expand_all || Some(rec_idx) == last_match;
                        let cur = self
                            .explicit_expand
                            .get(&rec_idx)
                            .copied()
                            .unwrap_or(default_exp);
                        self.explicit_expand.insert(rec_idx, !cur);
                        self.follow_tail = false;
                        self.needs_clear = true;
                    }
                } else if inside(self.composer_area) {
                    self.focus = Focus::Composer;
                }
            }
            _ => {}
        }
    }

    fn render(&mut self, frame: &mut ratatui::Frame) {
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(frame.area());
        let side_w = if self.sidebar_open { 30 } else { 7 };
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(side_w), Constraint::Min(20)])
            .split(root[0]);
        let right = if self.search_open {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(3), Constraint::Length(3)])
                .split(body[1])
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(0), Constraint::Min(3), Constraint::Length(3)])
                .split(body[1])
        };

        self.sidebar_area = body[0];
        self.search_area = right[0];
        self.log_area = right[1];
        self.composer_area = right[2];
        // Clickable `<<` / `>>` toggle target at bottom-right of sidebar
        let toggle_w = 5u16.min(body[0].width);
        self.sidebar_toggle_area = Rect::new(
            body[0].x + body[0].width.saturating_sub(toggle_w),
            body[0].y + body[0].height.saturating_sub(1),
            toggle_w,
            1,
        );

        // Sidebar channel list (collapses to a 7-col status+avatar rail; click `<<`/`>>` to toggle)
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for r in &self.records {
            if !r.from_pane.is_empty() {
                *counts.entry(&r.from_pane).or_default() += 1;
            }
            if !r.to_pane.is_empty() {
                *counts.entry(&r.to_pane).or_default() += 1;
            }
        }
        let items: Vec<ListItem> = self
            .channel_ids
            .iter()
            .map(|cid| {
                if cid == "#all" {
                    let label = if self.sidebar_open {
                        format!("# all ({})", self.records.len())
                    } else {
                        format!("# {:<3}", self.records.len())
                    };
                    return ListItem::new(Line::from(Span::styled(
                        label,
                        Style::default().add_modifier(Modifier::BOLD),
                    )));
                }
                let agent = self.agents.iter().find(|a| &a.pane_id == cid);
                let (icon, ic_col) = status_icon(agent.map(|a| a.status.as_str()).unwrap_or(""));
                let fam = self.agent_families.get(cid).map(String::as_str).unwrap_or("other");
                if !self.sidebar_open {
                    return ListItem::new(Line::from(vec![
                        Span::styled(format!("{icon} "), Style::default().fg(ic_col)),
                        Span::raw(avatar(cid, fam)),
                    ]));
                }
                let name = self.agent_names.get(cid).map(String::as_str).unwrap_or(cid);
                let proj = self.agent_projects.get(cid).map(String::as_str).unwrap_or(cid);
                let n = counts.get(cid.as_str()).copied().unwrap_or(0);
                let mut spans = vec![
                    Span::styled(format!("{icon} "), Style::default().fg(ic_col)),
                    Span::raw(format!("{} ", avatar(cid, fam))),
                    Span::styled(
                        name.to_string(),
                        Style::default()
                            .fg(project_color(proj))
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                if n > 0 {
                    spans.push(Span::styled(
                        format!(" ({n})"),
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                    ));
                }
                if name != cid {
                    spans.push(Span::styled(
                        format!(" {cid}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let sidebar_border = if self.focus == Focus::Channels {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let side_block = if self.sidebar_open {
            Block::default()
                .title(" CHANNELS ")
                .title_bottom(
                    Line::from(Span::styled(" << ", Style::default().fg(Color::Cyan)))
                        .right_aligned(),
                )
        } else {
            Block::default().title_bottom(
                Line::from(Span::styled(" >> ", Style::default().fg(Color::Cyan))).right_aligned(),
            )
        };
        let list = List::new(items)
            .block(side_block.borders(Borders::ALL).border_style(sidebar_border))
            .highlight_style(Style::default().bg(Color::Rgb(45, 50, 65)));
        frame.render_stateful_widget(list, body[0], &mut self.list_state);

        // Optional search / filter bar
        if self.search_open {
            let q = self.search.value().trim();
            let shown = self.records.iter().filter(|r| self.matches_channel(r)).count();
            let search_title = if q.is_empty() {
                " Filter (Esc to clear) ".to_string()
            } else {
                format!(" Filter ({shown}/{}) — Esc to clear ", self.records.len())
            };
            let sw = right[0].width.saturating_sub(2) as usize;
            let s_scroll = self.search.visual_scroll(sw);
            let s_text = if self.search.value().is_empty() {
                Line::from(Span::styled(
                    "Type text, agent name, or pane ID to filter...",
                    Style::default().fg(Color::DarkGray),
                ))
            } else {
                Line::from(Span::raw(self.search.value()))
            };
            let s_border = if self.focus == Focus::Search {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            frame.render_widget(
                Paragraph::new(s_text)
                    .scroll((0, s_scroll as u16))
                    .block(
                        Block::default()
                            .title(search_title)
                            .borders(Borders::ALL)
                            .border_style(s_border),
                    ),
                right[0],
            );
            if self.focus == Focus::Search {
                let cx = self.search.visual_cursor().saturating_sub(s_scroll) as u16;
                frame.set_cursor_position((
                    right[0].x + 1 + cx.min(right[0].width.saturating_sub(3)),
                    right[0].y + 1,
                ));
            }
        }

        // Main log (pre-wrapped to inner_w so collapse thresholds & click hit-testing are exact)
        let inner_w = right[1].width.saturating_sub(2).max(1) as usize;
        let inner_h = right[1].height.saturating_sub(2).max(1) as usize;
        let tagged = self.build_log_lines(inner_w);
        self.row_to_record.clear();
        let mut log_lines = Vec::with_capacity(tagged.len());
        for (owner, line) in tagged {
            self.row_to_record.push(owner);
            log_lines.push(line);
        }
        let total_rows = self.row_to_record.len();
        let max_scroll = total_rows.saturating_sub(inner_h);
        if self.follow_tail || self.scroll >= max_scroll {
            self.scroll = max_scroll;
            self.follow_tail = true;
        }
        let ch = self.current_channel();
        let scroll_badge = if self.follow_tail { "" } else { " [scrolled]" };
        let filter_badge = if self.search.value().trim().is_empty() {
            String::new()
        } else {
            format!(" [filter: {:?}]", self.search.value().trim())
        };
        let topic = if ch == "#all" {
            format!(
                " #all — {}{}{} ",
                if self.demo { "demo" } else { "peer-chat.jsonl" },
                filter_badge,
                scroll_badge
            )
        } else {
            let nm = self.agent_names.get(ch).map(String::as_str).unwrap_or(ch);
            format!(" {nm} ({ch}){filter_badge}{scroll_badge} ")
        };
        // Render only the visible slice (avoids u16::MAX scroll clamp and keeps huge logs fast).
        let end = (self.scroll + inner_h).min(log_lines.len());
        let visible_slice: Vec<Line<'static>> = if self.scroll < end {
            log_lines[self.scroll..end].to_vec()
        } else {
            Vec::new()
        };
        let log_widget = Paragraph::new(visible_slice).block(
            Block::default()
                .title(topic)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
        frame.render_widget(log_widget, right[1]);
        if max_scroll > 0 {
            let mut sb_state = ScrollbarState::new(max_scroll).position(self.scroll);
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight),
                right[1],
                &mut sb_state,
            );
        }

        // Composer (backed by tui-input: word jumps, Ctrl+U/W/K/A/E, horizontal scroll)
        let comp_w = right[2].width.saturating_sub(2) as usize;
        let input_scroll = self.input.visual_scroll(comp_w);
        let placeholder = if ch == "#all" {
            "Select a pane or type `/to <pane> <message>` (or `^F` to search)"
        } else {
            "Message selected pane (or `/to <pane> <msg>`, `/all`, `^F` search)"
        };
        let composer_text = if self.input.value().is_empty() {
            Line::from(Span::styled(placeholder, Style::default().fg(Color::DarkGray)))
        } else {
            Line::from(Span::raw(self.input.value()))
        };
        let comp_border = if self.focus == Focus::Composer {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let composer = Paragraph::new(composer_text)
            .scroll((0, input_scroll as u16))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(comp_border),
            );
        frame.render_widget(composer, right[2]);
        if self.focus == Focus::Composer {
            let cx = self.input.visual_cursor().saturating_sub(input_scroll) as u16;
            frame.set_cursor_position((
                right[2].x + 1 + cx.min(right[2].width.saturating_sub(3)),
                right[2].y + 1,
            ));
        }

        // Footer bar
        let footer = if let Some((msg, t)) = &self.status_msg
            && t.elapsed() < Duration::from_secs(6)
        {
            Line::from(Span::styled(format!(" {msg}"), Style::default().fg(Color::Yellow)))
        } else {
            Line::from(Span::styled(
                " ^Q Quit  ^F Search  Alt+B/^O Sidebar  ^T Expand/Collapse  ^R Refresh  Tab Focus  Wheel/PgUp Scroll",
                Style::default().fg(Color::DarkGray),
            ))
        };
        frame.render_widget(Paragraph::new(footer), root[1]);
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        ratatui::restore();
    }
}

pub fn run(log: Option<PathBuf>, demo: bool) -> Result<ExitCode, String> {
    let log_path = log.unwrap_or_else(default_log_path);
    let mut app = App::new(log_path, demo);
    let mut terminal = ratatui::init();
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)
        .map_err(|e| format!("terminal mode enable failed: {e}"))?;

    let mut last_poll = Instant::now();
    let mut last_agents = Instant::now();
    let mut quit = false;

    while !quit {
        if let Ok((original, res)) = app.send_rx.try_recv() {
            match res {
                Ok(()) => {
                    app.poll_log();
                    app.set_status("Sent");
                }
                Err(e) => {
                    // Restore unsent draft if the user hasn't started typing something else.
                    if app.input.value().is_empty() {
                        app.input = Input::from(original);
                    }
                    app.set_status(format!("Send failed: {e}"));
                }
            }
        }
        if last_poll.elapsed() >= Duration::from_millis(500) {
            app.poll_log();
            last_poll = Instant::now();
        }
        if last_agents.elapsed() >= Duration::from_secs(5) {
            app.refresh_agents();
            last_agents = Instant::now();
        }

        if app.needs_clear {
            let _ = terminal.clear();
            app.needs_clear = false;
        }
        terminal
            .draw(|f| app.render(f))
            .map_err(|e| format!("draw error: {e}"))?;

        if event::poll(Duration::from_millis(120)).map_err(|e| format!("poll error: {e}"))? {
            match event::read().map_err(|e| format!("event error: {e}"))? {
                Event::Key(k) => quit = app.handle_key(k),
                Event::Mouse(m) => app.handle_mouse(m.kind, m.column, m.row),
                Event::Paste(text) => {
                    let single_line = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
                    let target_input = if app.focus == Focus::Search {
                        &mut app.search
                    } else {
                        &mut app.input
                    };
                    for ch in single_line.chars() {
                        target_input.handle_event(&Event::Key(KeyEvent::new(
                            KeyCode::Char(ch),
                            KeyModifiers::NONE,
                        )));
                    }
                    if app.focus == Focus::Search {
                        app.follow_tail = true;
                        app.needs_clear = true;
                    }
                }
                Event::Resize(_, _) => app.needs_clear = true,
                _ => {}
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tui_markdown_preserves_think_and_does_not_corrupt_code_spans() {
        let lines = render_markdown(
            "zero <think> touch and `Vec<String>` and **bold**\n```rust\nlet x: Option<Vec<u8>> = None;\n```",
            "  ",
        );
        let joined: String = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("zero <think> touch"), "got: {joined}");
        assert!(joined.contains("Vec<String>"), "corrupted inline code: {joined}");
        assert!(!joined.contains(r"Vec\<String>"), "backslash leaked into inline code: {joined}");
        assert!(joined.contains("Option<Vec<u8>>"), "corrupted fenced code: {joined}");
    }

    #[test]
    fn poll_log_handles_partial_eof_line_without_data_loss() {
        let dir = env::temp_dir().join(format!("herdr_chat_poll_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chat.jsonl");
        let rec = ChatRecord {
            ts: "2026-12-29T07:45:00Z".into(),
            from_pane: "w1:p1".into(),
            from_sender: "worker@agy w1:p1 (box:/tmp)".into(),
            to_pane: "w1:p2".into(),
            to_target: "w1:p2".into(),
            to_agent: "pi".into(),
            to_name: "planner".into(),
            machine: None,
            body: "split write test".into(),
            ok: true,
        };
        let full = format!("{}\n", serde_json::to_string(&rec).unwrap());
        let (part1, part2) = full.split_at(full.len() / 2);

        let mut app = App::new(path.clone(), false);
        std::fs::write(&path, part1).unwrap();
        app.poll_log();
        assert_eq!(app.records.len(), 0);
        assert_eq!(app.file_pos, 0);

        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(part2.as_bytes()).unwrap();
        app.poll_log();
        assert_eq!(app.records.len(), 1);
        assert_eq!(app.records[0].body, "split write test");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_click_respects_scroll_offset() {
        let mut app = App::new(PathBuf::from("/tmp/nonexistent.jsonl"), true);
        app.sidebar_area = Rect::new(0, 0, 30, 10);
        app.sidebar_toggle_area = Rect::new(25, 9, 5, 1);
        *app.list_state.offset_mut() = 2;
        // Row 1 inside sidebar -> offset(2) + 0 = index 2 ("w1:p2")
        app.handle_mouse(MouseEventKind::Down(MouseButton::Left), 5, 1);
        assert_eq!(app.list_state.selected(), Some(2));
    }

    #[test]
    fn format_local_time_parses_rfc3339_and_falls_back() {
        let out = format_local_time("2026-12-29T07:43:11Z");
        assert_eq!(out.len(), 8);
        assert_eq!(&out[2..3], ":");
        assert_eq!(&out[5..6], ":");
        assert_eq!(format_local_time("bad"), "??:??:??");
    }

    #[test]
    fn search_filter_and_sidebar_toggle() {
        let mut app = App::new(PathBuf::from("/tmp/nonexistent.jsonl"), true);
        assert_eq!(app.records.len(), 2);
        app.search = Input::from("backoff");
        let matched: Vec<_> = app.records.iter().filter(|r| app.matches_channel(r)).collect();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].from_pane, "w1:p1");

        app.search = Input::from("reviewer");
        let matched: Vec<_> = app.records.iter().filter(|r| app.matches_channel(r)).collect();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].from_pane, "w2:p1");

        assert!(app.sidebar_open);
        app.focus = Focus::Channels;
        app.toggle_sidebar();
        assert!(!app.sidebar_open);
        assert!(app.focus == Focus::Composer);
    }
}
