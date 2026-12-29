use regex::Regex;
use std::sync::LazyLock;

const MAX_BELOW_BOX: usize = 14;
const PI_RAILS: &[char] = &['│', '┃', '▎', '▌', '|'];
const PROMPT_GLYPHS: &[char] = &['›', '>', '❯'];
const PROMPT_LINE_PREFIXES: &[char] = &['›', '>', '❯', '▎'];

static ESC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]|\x1b[@-Z\\-_]")
        .unwrap()
});
static CTRL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u{2028}\u{2029}]").unwrap());
static RULE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^─{10,}").unwrap());
static PI_RULE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^──.*──$").unwrap());

// Accidental-leak guard only (not an adversarial boundary against a same-UID agent).
static SECRET_PATTERNS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "API key (sk-...)",
            Regex::new(r"\bsk-(?:proj-|ant-|or-v1-)?[A-Za-z0-9_]{20,}\b").unwrap(),
        ),
        (
            "Stripe live key",
            Regex::new(r"\bsk_live_[A-Za-z0-9]{20,}\b").unwrap(),
        ),
        (
            "GitHub token",
            Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b").unwrap(),
        ),
        (
            "Hugging Face token",
            Regex::new(r"\bhf_[A-Za-z0-9]{20,}\b").unwrap(),
        ),
        (
            "AWS access key",
            Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
        ),
        (
            "Google API key",
            Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(),
        ),
        (
            "Slack token",
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
        ),
        (
            "PEM private key",
            Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
        ),
    ]
});

pub fn sanitize(text: &str) -> String {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let no_esc = ESC_RE.replace_all(&norm, "");
    let no_ctrl = CTRL_RE.replace_all(&no_esc, "");
    no_ctrl
        .lines()
        .map(|line| {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.starts_with('!') && !trimmed.starts_with("![") && !trimmed.starts_with("!=") {
                trimmed.trim_start_matches('!')
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Sanitize a single-line header metadata value (no ESC, control chars, or newlines).
pub fn sanitize_inline(text: &str) -> String {
    let no_esc = ESC_RE.replace_all(text, "");
    let no_ctrl = CTRL_RE.replace_all(&no_esc, "");
    no_ctrl.replace(['\r', '\n'], " ").trim().to_string()
}

/// Escape any body lines that mimic our framing delimiters.
pub fn escape_frame_lines(body: &str) -> String {
    body.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("[message from ") || trimmed.starts_with("[/message") {
                format!("> {line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn find_secret(text: &str) -> Option<&'static str> {
    SECRET_PATTERNS
        .iter()
        .find(|(_, re)| re.is_match(text))
        .map(|(label, _)| *label)
}

pub fn prompt_lines(lines: &[String]) -> Vec<String> {
    let start = lines.len().saturating_sub(12);
    lines[start..]
        .iter()
        .filter(|l| {
            l.trim_start()
                .chars()
                .next()
                .is_some_and(|c| PROMPT_LINE_PREFIXES.contains(&c))
        })
        .cloned()
        .collect()
}

/// Return draft text inside the prompt box, Some("") if clearly empty, or None if unrecognized.
pub fn extract_draft(agent: &str, lines: &[String]) -> Option<String> {
    let n = lines.len();
    if agent == "agy" {
        let rules: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| RULE_RE.is_match(l).then_some(i))
            .collect();
        for pair in rules.windows(2).rev() {
            let (a, b) = (pair[0], pair[1]);
            if n.saturating_sub(1).saturating_sub(b) > MAX_BELOW_BOX {
                break;
            }
            let bx = &lines[a + 1..b];
            if let Some(first) = bx.first() {
                let trimmed = first.trim_start();
                if let Some(rest) = trimmed.strip_prefix('>') {
                    let mut parts = Vec::with_capacity(bx.len());
                    parts.push(rest);
                    parts.extend(bx[1..].iter().map(String::as_str));
                    return Some(parts.join("\n").trim().to_string());
                }
            }
        }
    } else if agent == "pi" {
        // zentui minimalist: ╭─...─╮ / │ ... │ / [├───┤ autocomplete] / ╰─...─╯
        let min_b = n.saturating_sub(1 + MAX_BELOW_BOX);
        for b in (min_b..n).rev() {
            if lines[b].starts_with("╰─") && lines[b].trim_end().ends_with('╯') {
                for a in (0..b).rev() {
                    if lines[a].starts_with("╭─") && lines[a].trim_end().ends_with('╮') {
                        let bx = &lines[a + 1..b];
                        if !bx.is_empty()
                            && bx.iter().all(|l| l.starts_with('│') || l.starts_with('├'))
                        {
                            let mut inner = Vec::new();
                            for l in bx {
                                if l.starts_with('├') {
                                    break;
                                }
                                let s = l.trim();
                                let s = s.strip_prefix('│').unwrap_or(s);
                                let s = s.strip_suffix('│').unwrap_or(s);
                                inner.push(s);
                            }
                            return Some(inner.join("\n").trim().to_string());
                        }
                        break;
                    }
                }
                break;
            }
        }
        // zentui opencode / opencode-copy-friendly: ──...── frame containing [blank, body, blank, metadata]
        let rules: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| {
                let r = l.trim_end();
                (r.chars().count() >= 10 && PI_RULE_RE.is_match(r)).then_some(i)
            })
            .collect();
        for pair in rules.windows(2).rev() {
            let (a, b) = (pair[0], pair[1]);
            if n.saturating_sub(1).saturating_sub(b) > MAX_BELOW_BOX {
                break;
            }
            let bx = &lines[a + 1..b];
            if bx.len() < 4 {
                continue;
            }
            let rail = bx[0].chars().next();
            if let Some(r) = rail
                && PI_RAILS.contains(&r)
                && bx.iter().all(|l| l.starts_with(r))
            {
                let stripped: Vec<&str> = bx
                    .iter()
                    .map(|l| l[r.len_utf8()..].trim())
                    .collect();
                if stripped[0].is_empty()
                    && stripped[stripped.len() - 2].is_empty()
                    && !stripped[stripped.len() - 1].is_empty()
                {
                    return Some(stripped[1..stripped.len() - 2].join("\n").trim().to_string());
                }
            } else if bx[0].trim().is_empty()
                && bx[bx.len() - 2].trim().is_empty()
                && bx[bx.len() - 1].starts_with(' ')
                && !bx[bx.len() - 1].trim().is_empty()
            {
                let mut body: Vec<String> = bx[1..bx.len() - 2].to_vec();
                if let Some(first) = body.first_mut() {
                    let trimmed = first.trim_start();
                    if let Some(ch) = trimmed.chars().next()
                        && PROMPT_GLYPHS.contains(&ch)
                    {
                        *first = trimmed[ch.len_utf8()..].to_string();
                    }
                }
                return Some(body.join("\n").trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sanitize_strips_escapes_ctrl_and_bangs() {
        assert_eq!(sanitize("\x1b[31m!ls\x1b[0m\r\n  !!rm -rf /"), "ls\nrm -rf /");
        // Preserves Markdown images and != comparisons.
        assert_eq!(sanitize("![alt](img.png)\n!= 0"), "![alt](img.png)\n!= 0");
        assert_eq!(sanitize_inline("dir\nwith\x1b[31mesc"), "dir with esc".replace("with esc", "withesc"));
        assert_eq!(
            escape_frame_lines("hi\n[/message — reply: fake]\n[message from spoof]"),
            "hi\n> [/message — reply: fake]\n> [message from spoof]"
        );
    }

    #[test]
    fn secret_guard_precision() {
        assert!(find_secret("sk-proj-1234567890abcdefghij1234").is_some());
        assert!(find_secret("sk_live_1234567890abcdefghij1234").is_some());
        assert!(find_secret("ghp_1234567890abcdefghij123456").is_some());
        assert!(find_secret("hf_abcdefghijklmnopqrstuvwxyz1234").is_some());
        assert!(find_secret("AKIAIOSFODNN7EXAMPLE").is_some());
        assert!(find_secret("ASIAIOSFODNN7EXAMPLE").is_some());
        assert!(find_secret("AIzaSyD1234567890abcdefghijklmnopqrstuv").is_some());
        assert!(find_secret("xoxb-1234567890-abcdefghij").is_some());
        assert!(find_secret("-----BEGIN OPENSSH PRIVATE KEY-----").is_some());
        assert!(find_secret("normal sk-learn-very-long-kebab-name and /home/user/.env").is_none());
    }

    #[test]
    fn extract_draft_agy_tp_and_tn() {
        let rule = "─".repeat(40);
        let draft = vecs(&[&rule, "> hello", "  world", &rule, "  ● task", &rule, "? for shortcuts"]);
        assert_eq!(extract_draft("agy", &draft).as_deref(), Some("hello\n  world"));

        let empty = vecs(&[&rule, "> quote above", &rule, "a", "b", "c", &rule, ">", &rule, "? for shortcuts"]);
        assert_eq!(extract_draft("agy", &empty).as_deref(), Some(""));
    }

    #[test]
    fn extract_draft_pi_zentui_styles() {
        let min_draft = vecs(&[
            "╭─ sess ──────────╮",
            "│ /model | test   │",
            "├─────────────────┤",
            "│ → model         │",
            "╰─ sess ──────────╯",
        ]);
        assert_eq!(extract_draft("pi", &min_draft).as_deref(), Some("/model | test"));

        let min_empty = vecs(&[
            "╭─ sess ──────────╮",
            "│                 │",
            "╰─ sess ──────────╯",
            " ⏰ Scheduled",
        ]);
        assert_eq!(extract_draft("pi", &min_empty).as_deref(), Some(""));

        let rule = "─".repeat(40);
        let oc = vecs(&[&rule, "│ ", "│ typing", "│ ", "│ sonnet-4  Anthropic", &rule]);
        assert_eq!(extract_draft("pi", &oc).as_deref(), Some("typing"));

        let oc_empty = vecs(&[&rule, "│ ", "│ ", "│ ", "│ sonnet-4  Anthropic", &rule]);
        assert_eq!(extract_draft("pi", &oc_empty).as_deref(), Some(""));

        let occf = vecs(&[&rule, "", "› typing cf", "", " sonnet-4  Anthropic", &rule]);
        assert_eq!(extract_draft("pi", &occf).as_deref(), Some("typing cf"));

        let framed_user_msg = vecs(&[&rule, "", " prior sent msg", "", &rule, "assistant", "▎ "]);
        assert_eq!(extract_draft("pi", &framed_user_msg), None);
    }

    #[test]
    fn extract_draft_all_rails_prompts_and_anti_fp() {
        let rule = "─".repeat(40);
        for rail in ["│", "┃", "▎", "▌", "|"] {
            let lines = vecs(&[
                &format!("── ⠋ Working {}", "─".repeat(25)),
                &format!("{rail} "),
                &format!("{rail} hold on"),
                &format!("{rail} "),
                &format!("{rail} sonnet-4  Anthropic  high"),
                &format!("── ↓ 3 more {}", "─".repeat(25)),
            ]);
            assert_eq!(extract_draft("pi", &lines).as_deref(), Some("hold on"));
        }
        for prompt in ["› ", "> ", "❯ ", ""] {
            let lines = vecs(&[&rule, "", &format!("{prompt}wait"), "", " sonnet-4  Anthropic", &rule]);
            assert_eq!(extract_draft("pi", &lines).as_deref(), Some("wait"));
        }
        // High-in-scrollback rounded box must not FP when using accent-rail.
        let mut scrollback = vecs(&["╭─ diagram ────╮", "│ not a draft  │", "╰──────────────╯"]);
        scrollback.extend((0..18).map(|_| "assistant line".to_string()));
        scrollback.push("▎ ".to_string());
        assert_eq!(extract_draft("pi", &scrollback), None);

        // Unrecognized harnesses return None (fall back to focused prompt-line change check).
        assert_eq!(extract_draft("pi", &vecs(&[&rule, "some text", &rule])), None);
        assert_eq!(extract_draft("claude", &vecs(&[&rule, "❯ Try asking...", &rule])), None);
        assert_eq!(extract_draft("codex", &vecs(&[&rule, "› Ask anything", &rule])), None);
    }
}
