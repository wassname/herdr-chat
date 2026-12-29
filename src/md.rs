use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Render Markdown into ratatui Lines, preserving literal tags like `<think>` instead of stripping HTML.
pub fn render_markdown(input: &str, indent: &str) -> Vec<Line<'static>> {
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let parser = Parser::new_ext(input, opts);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default()];
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_code_block = false;
    let mut in_blockquote = false;

    let flush = |lines: &mut Vec<Line<'static>>, cur: &mut Vec<Span<'static>>| {
        if !cur.is_empty() {
            lines.push(Line::from(std::mem::take(cur)));
        }
    };

    let push_prefix = |cur: &mut Vec<Span<'static>>,
                       indent: &str,
                       in_blockquote: bool,
                       depth: usize| {
        if cur.is_empty() {
            let mut pref = indent.to_string();
            if in_blockquote {
                pref.push_str("│ ");
            }
            if depth > 1 {
                pref.push_str(&"  ".repeat(depth - 1));
            }
            if !pref.is_empty() {
                let st = if in_blockquote {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default()
                };
                cur.push(Span::styled(pref, st));
            }
        }
    };

    for ev in parser {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { .. } => {
                    flush(&mut lines, &mut cur);
                    let base = *style_stack.last().unwrap();
                    style_stack.push(base.fg(Color::Cyan).add_modifier(Modifier::BOLD));
                }
                Tag::Strong => {
                    let base = *style_stack.last().unwrap();
                    style_stack.push(base.add_modifier(Modifier::BOLD));
                }
                Tag::Emphasis => {
                    let base = *style_stack.last().unwrap();
                    style_stack.push(base.add_modifier(Modifier::ITALIC));
                }
                Tag::Strikethrough => {
                    let base = *style_stack.last().unwrap();
                    style_stack.push(base.add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::BlockQuote(_) => {
                    flush(&mut lines, &mut cur);
                    in_blockquote = true;
                    let base = *style_stack.last().unwrap();
                    style_stack.push(base.fg(Color::Gray).add_modifier(Modifier::ITALIC));
                }
                Tag::CodeBlock(_) => {
                    flush(&mut lines, &mut cur);
                    in_code_block = true;
                }
                Tag::List(start) => {
                    flush(&mut lines, &mut cur);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush(&mut lines, &mut cur);
                    let depth = list_stack.len();
                    push_prefix(&mut cur, indent, in_blockquote, depth);
                    let marker = match list_stack.last_mut() {
                        Some(Some(num)) => {
                            let s = format!("{num}. ");
                            *num += 1;
                            s
                        }
                        _ => "• ".to_string(),
                    };
                    cur.push(Span::styled(marker, Style::default().fg(Color::Yellow)));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => {
                    flush(&mut lines, &mut cur);
                }
                TagEnd::Heading(_) | TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                    if style_stack.len() > 1 {
                        style_stack.pop();
                    }
                    if matches!(tag, TagEnd::Heading(_)) {
                        flush(&mut lines, &mut cur);
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush(&mut lines, &mut cur);
                    in_blockquote = false;
                    if style_stack.len() > 1 {
                        style_stack.pop();
                    }
                }
                TagEnd::CodeBlock => {
                    flush(&mut lines, &mut cur);
                    in_code_block = false;
                }
                TagEnd::List(_) => {
                    flush(&mut lines, &mut cur);
                    list_stack.pop();
                }
                TagEnd::Item => {
                    flush(&mut lines, &mut cur);
                }
                _ => {}
            },
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                let st = if in_code_block {
                    Style::default().fg(Color::Green)
                } else {
                    *style_stack.last().unwrap()
                };
                for (i, part) in text.split('\n').enumerate() {
                    if i > 0 {
                        flush(&mut lines, &mut cur);
                    }
                    if part.is_empty() && in_code_block {
                        continue;
                    }
                    push_prefix(&mut cur, indent, in_blockquote, list_stack.len());
                    if in_code_block {
                        cur.push(Span::styled(format!("  {part}"), st));
                    } else {
                        cur.push(Span::styled(part.to_string(), st));
                    }
                }
            }
            Event::Code(code) => {
                push_prefix(&mut cur, indent, in_blockquote, list_stack.len());
                cur.push(Span::styled(
                    code.to_string(),
                    Style::default().fg(Color::Yellow).bg(Color::Rgb(40, 42, 54)),
                ));
            }
            Event::SoftBreak => {
                if !cur.is_empty() {
                    cur.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                flush(&mut lines, &mut cur);
            }
            Event::Rule => {
                flush(&mut lines, &mut cur);
                lines.push(Line::from(Span::styled(
                    format!("{indent}────────────────────────"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            _ => {}
        }
    }
    flush(&mut lines, &mut cur);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_literal_think_tags() {
        let lines = render_markdown("zero <think> touch and **bold** `code`", "  ");
        let joined: String = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("zero <think> touch"));
        assert!(joined.contains("bold"));
        assert!(joined.contains("code"));
    }
}
