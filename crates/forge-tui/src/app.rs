use crate::theme::THEME;
use crate::tool_display::{
    format_tool_detail, humanize_provider_error, summarize_tool_output, TOOL_STATUS_VISIBLE_MAX,
};
use anyhow::Result;
use chrono::Utc;
use forge_core::{
    Agent, AgentEvent, ApprovalGate, Interactivity, OptionsGate, Session, SessionStore, TodoItem,
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
    Frame,
};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

fn char_boundary_at_or_before(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}
const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

/// Tiny in-progress hint for a tool call (path/pattern), never a full JSON blob.
fn short_tool_args_hint(name: &str, arguments: &str) -> String {
    let keys: &[&str] = match name {
        "read_file" | "write_file" | "edit_file" | "apply_patch" | "code_outline" => {
            &["path", "file", "target_file"]
        }
        "grep" | "search" | "search_files" => &["pattern", "query"],
        "list_dir" | "list_directory" => &["path", "target_directory", "dir"],
        "shell" | "run_terminal_command" | "run_tests" => &["command"],
        "gitlab_investigate_failed_jobs" => &["url"],
        "credential_status" => &["variable_names"],
        _ => &["path", "pattern", "query", "command", "url"],
    };
    for key in keys {
        if let Some(v) = json_string_field(arguments, key) {
            return truncate_str(&v, 48);
        }
    }
    String::new()
}

fn json_string_field(raw: &str, key: &str) -> Option<String> {
    // Lightweight extractor: "key": "value" (handles basic escapes).
    let needle = format!("\"{key}\"");
    let rest = raw.get(raw.find(&needle)? + needle.len()..)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(match next {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
            }
            '"' => break,
            other => out.push(other),
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + 2);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Selection-aware span push: splits `text` into selected/unselected segments
/// so copy ranges stay byte-accurate while styling differs.
fn push_segment(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    fg: Color,
    bg: Option<Color>,
    modifier: Modifier,
    abs_start: usize,
    sel_start: usize,
    sel_end: usize,
) {
    let abs_end = abs_start + text.len();
    let has_selection = sel_start != sel_end && abs_start < sel_end && abs_end > sel_start;

    if !has_selection {
        let mut style = Style::default().fg(fg).add_modifier(modifier);
        if let Some(bg) = bg {
            style = style.bg(bg);
        }
        spans.push(Span::styled(text.to_string(), style));
        return;
    }

    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut current_segment = String::new();
    let mut segment_selected = false;

    for (idx, (byte_idx, c)) in chars.iter().enumerate() {
        let char_abs = abs_start + byte_idx;
        let is_char_selected = char_abs >= sel_start && char_abs < sel_end;

        if idx == 0 {
            segment_selected = is_char_selected;
            current_segment.push(*c);
        } else if is_char_selected == segment_selected {
            current_segment.push(*c);
        } else {
            let style = if segment_selected {
                Style::default()
                    .bg(THEME.selection_bg)
                    .fg(THEME.selection_fg)
                    .add_modifier(modifier)
            } else {
                Style::default().fg(fg).add_modifier(modifier)
            };
            spans.push(Span::styled(current_segment, style));
            segment_selected = is_char_selected;
            current_segment = c.to_string();
        }
    }
    if !current_segment.is_empty() {
        let style = if segment_selected {
            Style::default()
                .bg(THEME.selection_bg)
                .fg(THEME.selection_fg)
                .add_modifier(modifier)
        } else {
            Style::default().fg(fg).add_modifier(modifier)
        };
        spans.push(Span::styled(current_segment, style));
    }
}

/// Apply a background to every span on a line, preserving the selection highlight.
fn add_line_bg(line: &mut Line<'static>, bg: Color) {
    for span in line.spans.iter_mut() {
        if span.style.bg == Some(THEME.selection_bg) {
            continue;
        }
        span.style = span.style.bg(bg);
    }
}

/// Code-fence body: light token tinting (strings, comments, numbers).
fn render_code_line(
    line_str: &str,
    base_idx: usize,
    sel_start: usize,
    sel_end: usize,
) -> Line<'static> {
    let mut spans = Vec::new();
    let chars: Vec<(usize, char)> = line_str.char_indices().collect();
    let mut i = 0;
    let mut seg_start = 0;
    let mut comment_rest = false;

    let push = |spans: &mut Vec<Span<'static>>, text: &str, fg: Color, rel: usize| {
        push_segment(
            spans,
            text,
            fg,
            None,
            Modifier::empty(),
            base_idx + rel,
            sel_start,
            sel_end,
        );
    };

    while i < chars.len() {
        if comment_rest {
            break;
        }
        let (b, c) = chars[i];
        let next = chars.get(i + 1).map(|(_, n)| *n);

        if (c == '/' && next == Some('/')) || (c == '-' && next == Some('-')) || c == '#' {
            if b > seg_start {
                push(
                    &mut spans,
                    &line_str[seg_start..b],
                    THEME.code_fg,
                    seg_start,
                );
            }
            push(&mut spans, &line_str[b..], THEME.code_comment, b);
            comment_rest = true;
            break;
        }

        if c == '"' || c == '\'' {
            if b > seg_start {
                push(
                    &mut spans,
                    &line_str[seg_start..b],
                    THEME.code_fg,
                    seg_start,
                );
            }
            let mut end = i + 1;
            let mut closed = false;
            while end < chars.len() {
                if chars[end].1 == '\\' {
                    end += 2;
                    continue;
                }
                if chars[end].1 == c {
                    closed = true;
                    break;
                }
                end += 1;
            }
            if closed {
                let content_end_byte = chars[end].0 + 1;
                push(
                    &mut spans,
                    &line_str[b..content_end_byte],
                    THEME.code_string,
                    b,
                );
                i = end + 1;
                seg_start = content_end_byte;
                continue;
            }
        }

        if c.is_ascii_digit() {
            if b > seg_start {
                push(
                    &mut spans,
                    &line_str[seg_start..b],
                    THEME.code_fg,
                    seg_start,
                );
            }
            let mut end = i + 1;
            while end < chars.len()
                && (chars[end].1.is_ascii_alphanumeric()
                    || chars[end].1 == '.'
                    || chars[end].1 == '_')
            {
                end += 1;
            }
            let num_end_byte = chars[end - 1].0 + chars[end - 1].1.len_utf8();
            push(&mut spans, &line_str[b..num_end_byte], THEME.code_number, b);
            i = end;
            seg_start = num_end_byte;
            continue;
        }

        i += 1;
    }

    if !comment_rest && seg_start < line_str.len() {
        push(&mut spans, &line_str[seg_start..], THEME.code_fg, seg_start);
    }

    Line::from(spans)
}

/// Byte length of a URL starting at `text` (must begin with http:// or https://).
/// Uses char iteration so multi-byte prefixes like `•` never get sliced mid-codepoint.
fn url_byte_len(text: &str) -> usize {
    let mut end = 0;
    for (j, c) in text.char_indices() {
        if c.is_whitespace() || matches!(c, ')' | ']' | '}' | '<' | '"' | '\'') {
            break;
        }
        end = j + c.len_utf8();
    }
    while end > 0 {
        let Some(last) = text[..end].chars().last() else {
            break;
        };
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Split plain text so `http(s)://...` URLs render in link style (blue + underline).
/// All slicing uses `str::find` / char boundaries — never raw byte increments.
fn push_text_with_urls(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    fg: Color,
    bg: Option<Color>,
    modifier: Modifier,
    abs_start: usize,
    sel_start: usize,
    sel_end: usize,
) {
    if text.is_empty() {
        return;
    }
    let mut remaining = text;
    let mut abs = abs_start;
    while !remaining.is_empty() {
        let https = remaining.find("https://");
        let http = remaining.find("http://");
        let start = match (https, http) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        match start {
            None => {
                push_segment(
                    spans,
                    remaining,
                    fg,
                    bg,
                    modifier,
                    abs,
                    sel_start,
                    sel_end,
                );
                break;
            }
            Some(0) => {
                let end = url_byte_len(remaining);
                if end == 0 {
                    // Safety: avoid infinite loop on a pathological token.
                    let ch = remaining.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                    push_segment(
                        spans,
                        &remaining[..ch],
                        fg,
                        bg,
                        modifier,
                        abs,
                        sel_start,
                        sel_end,
                    );
                    remaining = &remaining[ch..];
                    abs += ch;
                    continue;
                }
                push_segment(
                    spans,
                    &remaining[..end],
                    THEME.link,
                    None,
                    Modifier::UNDERLINED,
                    abs,
                    sel_start,
                    sel_end,
                );
                remaining = &remaining[end..];
                abs += end;
            }
            Some(idx) => {
                push_segment(
                    spans,
                    &remaining[..idx],
                    fg,
                    bg,
                    modifier,
                    abs,
                    sel_start,
                    sel_end,
                );
                remaining = &remaining[idx..];
                abs += idx;
            }
        }
    }
}

fn parse_line_markdown(
    line_str: &str,
    base_idx: usize,
    sel_start: usize,
    sel_end: usize,
    inside_code_block: bool,
    is_indicator: bool,
    default_fg: Color,
) -> Line<'static> {
    let mut spans = Vec::new();
    let is_header = line_str.starts_with("#");
    let is_prompt = line_str.starts_with("> ");
    let is_tool = line_str.starts_with("▾ ") || line_str.starts_with("▸ ");

    let line_fg = if is_indicator {
        default_fg
    } else if inside_code_block {
        THEME.code_fg
    } else if is_header || is_prompt {
        THEME.text_accent
    } else {
        THEME.text
    };

    let default_modifier = if is_header || is_prompt {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };

    let mut append_styled =
        |text: &str, fg: Color, bg: Option<Color>, modifier: Modifier, start_rel_offset: usize| {
            // URLs get distinct link styling unless we are already inside inline code.
            if bg.is_none() && (text.contains("https://") || text.contains("http://")) {
                push_text_with_urls(
                    &mut spans,
                    text,
                    fg,
                    bg,
                    modifier,
                    base_idx + start_rel_offset,
                    sel_start,
                    sel_end,
                );
            } else {
                push_segment(
                    &mut spans,
                    text,
                    fg,
                    bg,
                    modifier,
                    base_idx + start_rel_offset,
                    sel_start,
                    sel_end,
                );
            }
        };

    if is_indicator {
        append_styled(line_str, default_fg, None, Modifier::empty(), 0);
    } else if inside_code_block {
        return render_code_line(line_str, base_idx, sel_start, sel_end);
    } else if is_header || is_prompt || is_tool {
        append_styled(line_str, THEME.text_accent, None, Modifier::BOLD, 0);
    } else {
        let mut display_str = line_str;
        let mut offset = 0;

        let trimmed = line_str.trim_start();
        let leading_whitespace_len = line_str.len() - trimmed.len();

        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            if leading_whitespace_len > 0 {
                append_styled(
                    &line_str[..leading_whitespace_len],
                    THEME.text,
                    None,
                    Modifier::empty(),
                    0,
                );
            }
            append_styled(
                "• ",
                THEME.text_accent,
                None,
                Modifier::BOLD,
                leading_whitespace_len,
            );
            display_str = &trimmed[2..];
            offset = leading_whitespace_len + 2;
        }

        let chars: Vec<(usize, char)> = display_str.char_indices().collect();
        let mut i = 0;
        let mut normal_start_idx = 0;

        while i < chars.len() {
            if i + 1 < chars.len() && chars[i].1 == '*' && chars[i + 1].1 == '*' {
                if chars[i].0 > normal_start_idx {
                    append_styled(
                        &display_str[normal_start_idx..chars[i].0],
                        line_fg,
                        None,
                        default_modifier,
                        offset + normal_start_idx,
                    );
                }

                let mut bold_end_char_idx = i + 2;
                let mut found_bold_close = false;
                while bold_end_char_idx + 1 < chars.len() {
                    if chars[bold_end_char_idx].1 == '*' && chars[bold_end_char_idx + 1].1 == '*' {
                        found_bold_close = true;
                        break;
                    }
                    bold_end_char_idx += 1;
                }

                if found_bold_close {
                    let content_start = chars[i + 2].0;
                    let content_end = chars[bold_end_char_idx].0;
                    append_styled(
                        &display_str[content_start..content_end],
                        THEME.warning,
                        None,
                        Modifier::BOLD,
                        offset + content_start,
                    );
                    i = bold_end_char_idx + 2;
                    normal_start_idx = if i < chars.len() {
                        chars[i].0
                    } else {
                        display_str.len()
                    };
                    continue;
                }
            }

            if chars[i].1 == '*' && !(i + 1 < chars.len() && chars[i + 1].1 == '*') {
                let mut close = i + 1;
                let mut found_close = false;
                while close < chars.len() {
                    if chars[close].1 == '*'
                        && !(close + 1 < chars.len() && chars[close + 1].1 == '*')
                    {
                        found_close = true;
                        break;
                    }
                    close += 1;
                }

                if found_close && close > i + 1 {
                    if chars[i].0 > normal_start_idx {
                        append_styled(
                            &display_str[normal_start_idx..chars[i].0],
                            line_fg,
                            None,
                            default_modifier,
                            offset + normal_start_idx,
                        );
                    }
                    let content_start = chars[i + 1].0;
                    let content_end = chars[close].0;
                    append_styled(
                        &display_str[content_start..content_end],
                        line_fg,
                        None,
                        Modifier::ITALIC,
                        offset + content_start,
                    );
                    i = close + 1;
                    normal_start_idx = if i < chars.len() {
                        chars[i].0
                    } else {
                        display_str.len()
                    };
                    continue;
                }
            }

            if chars[i].1 == '`' {
                if chars[i].0 > normal_start_idx {
                    append_styled(
                        &display_str[normal_start_idx..chars[i].0],
                        line_fg,
                        None,
                        default_modifier,
                        offset + normal_start_idx,
                    );
                }

                let mut code_end_char_idx = i + 1;
                let mut found_code_close = false;
                while code_end_char_idx < chars.len() {
                    if chars[code_end_char_idx].1 == '`' {
                        found_code_close = true;
                        break;
                    }
                    code_end_char_idx += 1;
                }

                if found_code_close {
                    let content_start = chars[i + 1].0;
                    let content_end = chars[code_end_char_idx].0;
                    append_styled(
                        &display_str[content_start..content_end],
                        THEME.code_fg,
                        Some(THEME.code_bg),
                        Modifier::empty(),
                        offset + content_start,
                    );
                    i = code_end_char_idx + 1;
                    normal_start_idx = if i < chars.len() {
                        chars[i].0
                    } else {
                        display_str.len()
                    };
                    continue;
                }
            }

            i += 1;
        }

        if normal_start_idx < display_str.len() {
            append_styled(
                &display_str[normal_start_idx..],
                line_fg,
                None,
                default_modifier,
                offset + normal_start_idx,
            );
        }
    }

    Line::from(spans)
}

fn wrap_text(text: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    let mut start_idx = 0;

    for line in text.split('\n') {
        let line_len = line.len();
        if line_len == 0 {
            lines.push(start_idx..start_idx);
            start_idx += 1; // account for \n
            continue;
        }

        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut i = 0;

        while i < chars.len() {
            let mut word_end_char_idx = i;
            let mut width_so_far = 0;
            let mut last_space_char_idx = None;

            while word_end_char_idx < chars.len() {
                let (_, c) = chars[word_end_char_idx];
                let c_width = if c == '\t' { 4 } else { 1 };
                if width_so_far + c_width > width {
                    break;
                }
                width_so_far += c_width;
                if c == ' ' {
                    last_space_char_idx = Some(word_end_char_idx);
                }
                word_end_char_idx += 1;
            }

            let break_char_idx = if word_end_char_idx == chars.len() {
                word_end_char_idx
            } else if let Some(space_idx) = last_space_char_idx {
                space_idx + 1
            } else {
                word_end_char_idx
            };

            let break_char_idx = if break_char_idx <= i {
                i + 1
            } else {
                break_char_idx
            };

            let byte_start = start_idx + chars[i].0;
            let byte_end = if break_char_idx < chars.len() {
                start_idx + chars[break_char_idx].0
            } else {
                start_idx + line_len
            };

            lines.push(byte_start..byte_end);
            i = break_char_idx;
        }

        start_idx += line_len + 1; // account for \n
    }
    lines
}

fn write_clipboard(text: &str, app: &mut TuiApp) -> bool {
    app.yank_buffer = text.to_string();

    let local_res = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.to_string()));
    let osc_res = write_osc52(text);

    local_res.is_ok() || osc_res.is_ok()
}

fn write_osc52(text: &str) -> std::io::Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::io::Write;

    let encoded = STANDARD.encode(text);
    let osc_sequence = format!("\x1B]52;c;{}\x07", encoded);

    let mut stdout = std::io::stdout();
    stdout.write_all(osc_sequence.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn clean_copied_text(text: &str) -> String {
    let re_ansi = regex::Regex::new(r"\x1b\[[0-9;]*[a-zA-Z]").unwrap();
    let cleaned = re_ansi.replace_all(text, "").into_owned();

    let mut lines = Vec::new();
    for line in cleaned.lines() {
        let mut l = line;
        if l.starts_with("⊘ Running ") {
            l = &l["⊘ Running ".len()..];
        } else if l.starts_with("▾ ") {
            l = &l["▾ ".len()..];
        } else if l.starts_with("▸ ") {
            l = &l["▸ ".len()..];
        } else if l.starts_with("✔ ") {
            l = &l["✔ ".len()..];
        } else if l.starts_with("❌ ") {
            l = &l["❌ ".len()..];
        } else if l.starts_with("> ") {
            l = &l["> ".len()..];
        }
        lines.push(l);
    }

    lines.join("\n")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickType {
    Single,
    Double,
    Triple,
}

/// A tool call rendered as a card in the transcript. Detail is stored on the
/// card (not dumped into `output_text`) so the default view stays one line.
/// The header glyph shows ▾ expanded / ▸ collapsed.
/// Older cards are erased (`hidden`) so at most `TOOL_STATUS_VISIBLE_MAX`
/// tool-status lines stay visible (overwrite-same).
#[derive(Debug, Clone)]
struct ToolCard {
    /// Byte offset of the header glyph in `output_text`.
    header_start: usize,
    /// Byte offset just past the header text (before its trailing newline).
    header_end: usize,
    /// Byte offset where detail would be injected (right after the header line).
    body_start: usize,
    /// Exclusive end of any in-transcript body (usually equals `body_start`).
    body_end: usize,
    /// One-line summary used in the collapsed placeholder.
    summary: String,
    /// Full tool output kept off the main transcript until expanded.
    detail: String,
    collapsed: bool,
    is_error: bool,
    completed: bool,
    /// Erased from the transcript to keep the tool-status window small.
    hidden: bool,
}

/// Folded view region: a collapsed body replaced by a placeholder line.
/// `[folded_start, folded_end)` in the folded string corresponds to
/// `[orig_start, orig_end)` in `output_text`.
#[derive(Debug, Clone, Copy)]
struct FoldRegion {
    folded_start: usize,
    folded_end: usize,
    orig_start: usize,
    orig_end: usize,
}

#[derive(Debug, Clone)]
struct PendingApproval {
    tool_name: String,
    arguments: String,
}

/// An in-flight options prompt: the agent asked the user to pick a choice.
#[derive(Debug, Clone)]
struct OptionsState {
    prompt: String,
    options: Vec<String>,
    selected: usize,
    custom: String,
    /// Char index into `custom` for editing (arrows / backspace / insert).
    custom_cursor: usize,
}

impl OptionsState {
    fn text(&self) -> String {
        if self.selected < self.options.len() {
            self.options[self.selected].clone()
        } else {
            self.custom.trim().to_string()
        }
    }

    fn custom_selected(&self) -> bool {
        self.selected >= self.options.len()
    }

    fn insert_custom_char(&mut self, c: char) {
        let mut chars: Vec<char> = self.custom.chars().collect();
        let idx = self.custom_cursor.min(chars.len());
        chars.insert(idx, c);
        self.custom = chars.into_iter().collect();
        self.custom_cursor = idx + 1;
        self.selected = self.options.len();
    }

    fn backspace_custom(&mut self) {
        if self.custom_cursor == 0 {
            self.selected = self.options.len();
            return;
        }
        let mut chars: Vec<char> = self.custom.chars().collect();
        let idx = self.custom_cursor - 1;
        if idx < chars.len() {
            chars.remove(idx);
            self.custom = chars.into_iter().collect();
            self.custom_cursor = idx;
        }
        self.selected = self.options.len();
    }

    fn delete_custom(&mut self) {
        let mut chars: Vec<char> = self.custom.chars().collect();
        if self.custom_cursor < chars.len() {
            chars.remove(self.custom_cursor);
            self.custom = chars.into_iter().collect();
        }
        self.selected = self.options.len();
    }

    fn move_custom_cursor(&mut self, delta: isize) {
        let len = self.custom.chars().count() as isize;
        let next = (self.custom_cursor as isize + delta).clamp(0, len) as usize;
        self.custom_cursor = next;
        self.selected = self.options.len();
    }

    /// (row, col) of the custom cursor for a given wrap width (no hard newlines expected).
    fn custom_cursor_row_col(&self, wrap_width: u16) -> (u16, u16) {
        let w = wrap_width.max(1) as usize;
        let chars: Vec<char> = self.custom.chars().collect();
        let mut row = 0u16;
        let mut col = 0u16;
        for (idx, &c) in chars.iter().enumerate() {
            if idx >= self.custom_cursor {
                break;
            }
            if c == '\n' {
                row = row.saturating_add(1);
                col = 0;
            } else {
                col = col.saturating_add(1);
                if col as usize >= w {
                    row = row.saturating_add(1);
                    col = 0;
                }
            }
        }
        (row, col)
    }

    fn custom_line_count(&self, wrap_width: u16) -> u16 {
        let w = wrap_width.max(1) as usize;
        if self.custom.is_empty() {
            return 1;
        }
        let mut lines = 1u16;
        let mut col = 0usize;
        for c in self.custom.chars() {
            if c == '\n' {
                lines = lines.saturating_add(1);
                col = 0;
            } else {
                col += 1;
                if col >= w {
                    lines = lines.saturating_add(1);
                    col = 0;
                }
            }
        }
        // Trailing cursor on a fresh wrap row after a full line.
        if col == 0 && self.custom_cursor == self.custom.chars().count() && !self.custom.is_empty()
        {
            // already counted by wrap; keep
        }
        lines.max(1)
    }
}

pub struct TuiApp {
    pub input: String,
    /// Plain-text output log rendered with word wrap.
    output_text: String,
    pub status: String,
    pub model: String,
    pub provider: String,
    pub session_id: String,
    /// Absolute workspace / folder path shown on the top bar.
    pub workspace_path: String,
    pub show_help: bool,
    available_models: Vec<String>,
    show_model_picker: bool,
    /// Model in effect when the picker opened (Esc restores this).
    model_picker_original: Option<String>,
    model_picker_index: usize,

    // NEW FIELDS FOR TEXT SELECTION AND MOUSE
    pub last_output_area: std::cell::Cell<Rect>,
    /// Hit-test rect for the top workspace path bar.
    pub workspace_area: Cell<Rect>,
    pub selection: Option<(usize, usize)>,
    /// Char range into the displayed workspace bar text (` Workspace ` + path).
    pub workspace_selection: Option<(usize, usize)>,
    pub is_selecting_mouse: bool,
    /// True while dragging a selection on the workspace path bar.
    pub is_selecting_workspace: bool,
    pub double_click_state: Option<(Instant, usize)>,
    pub last_click_type: ClickType,
    pub yank_buffer: String,
    pub mouse_enabled: bool,
    pub restrict_to_workspace: bool,
    pub input_cursor_idx: usize,
    pub input_selection_start: Option<usize>,
    pub scroll_offset: Option<u16>,

    // PHASE 2: streaming chat / conversation
    pub input_history: Vec<String>,
    history_index: Option<usize>,
    pub frame: u64,
    tool_cards: Vec<ToolCard>,
    pending_tool_cards: VecDeque<usize>,
    pending_approval: Option<PendingApproval>,
    pub streaming: bool,

    // PHASE 3: options picker, todo panel, thought blocks, rich status bar
    pending_options: Option<OptionsState>,
    todos: Vec<TodoItem>,
    show_todo_panel: bool,
    todo_panel_pct: u16,
    todo_focus: bool,
    todo_selected: usize,
    current_thought: String,
    thinking_start: Option<Instant>,
    tokens_total: u64,
    last_usage: Option<(u32, u32, u32)>,
    context_window: usize,
    permission_mode: String,
    /// (input, output) price per 1M tokens for the current model, when known.
    model_price: Option<(f64, f64)>,
    /// Accumulated session cost in USD.
    total_cost: f64,
    side_area: Cell<Rect>,
    options_area: Cell<Rect>,
    /// When set, the event loop auto-starts the next long-running poll cycle.
    next_poll_at: Option<Instant>,
}

struct InFlight {
    handle: JoinHandle<(Session, Result<()>)>,
    rx: UnboundedReceiver<AgentEvent>,
}

/// UI -> agent channels for a running turn (approval + options picker).
struct UiChannels<'a> {
    approval: &'a mut Option<UnboundedSender<bool>>,
    options: &'a mut Option<UnboundedSender<String>>,
}

impl TuiApp {
    pub fn new(session: &Session, available_models: Vec<String>) -> Self {
        let model_picker_index = available_models
            .iter()
            .position(|m| m == &session.model)
            .unwrap_or(0);
        Self {
            input: String::new(),
            output_text: "Harmony ready. Type a message or /help for commands.\n".into(),
            status: "idle".into(),
            model: session.model.clone(),
            provider: "unknown".into(),
            session_id: session.id.clone(),
            workspace_path: session.workspace.display().to_string(),
            show_help: false,
            available_models,
            show_model_picker: false,
            model_picker_original: None,
            model_picker_index,
            last_output_area: std::cell::Cell::new(Rect::default()),
            workspace_area: std::cell::Cell::new(Rect::default()),
            selection: None,
            workspace_selection: None,
            is_selecting_mouse: false,
            is_selecting_workspace: false,
            double_click_state: None,
            last_click_type: ClickType::Single,
            yank_buffer: String::new(),
            // Interactive mouse capture is on by default so wheel scrolling works immediately.
            mouse_enabled: true,
            restrict_to_workspace: true,
            input_cursor_idx: 0,
            input_selection_start: None,
            scroll_offset: None,
            input_history: Vec::new(),
            history_index: None,
            frame: 0,
            tool_cards: Vec::new(),
            pending_tool_cards: VecDeque::new(),
            pending_approval: None,
            streaming: false,
            pending_options: None,
            todos: session.todos.clone(),
            // Hidden by default; open with Ctrl+T or `/todo`.
            show_todo_panel: false,
            todo_panel_pct: 30,
            todo_focus: false,
            todo_selected: 0,
            current_thought: String::new(),
            thinking_start: None,
            tokens_total: 0,
            last_usage: None,
            context_window: 0,
            permission_mode: "allow".into(),
            model_price: None,
            total_cost: 0.0,
            side_area: std::cell::Cell::new(Rect::default()),
            options_area: std::cell::Cell::new(Rect::default()),
            next_poll_at: None,
        }
    }

    fn ensure_newline(&mut self) {
        if !self.output_text.is_empty() && !self.output_text.ends_with('\n') {
            self.output_text.push('\n');
        }
    }

    fn normalize_trailing_newlines(&mut self) {
        let before = self.output_text.len();
        self.output_text = self.output_text.trim_end().to_string();
        self.output_text.push('\n');
        let after = self.output_text.len();
        if after == before {
            return;
        }
        // trim_end only removes a suffix, so clamp card offsets that pointed past
        // the new end (keeps collapse/expand mapping valid).
        let max = after;
        for card in &mut self.tool_cards {
            card.header_start = card.header_start.min(max);
            card.header_end = card.header_end.min(max);
            card.body_start = card.body_start.min(max);
            card.body_end = card.body_end.min(max);
        }
    }

    pub fn push_output(&mut self, text: &str, _style: Style) {
        if text.is_empty() {
            return;
        }
        self.ensure_newline();
        self.output_text.push_str(text);
        self.normalize_trailing_newlines();
        self.trim_output_if_needed();
    }

    pub fn append_stream(&mut self, text: &str, _style: Style) {
        if text.is_empty() {
            return;
        }
        self.output_text.push_str(text);
        self.trim_output_if_needed();
    }

    /// Keep the output buffer bounded so wrap/scroll stays correct and fast
    /// for long interactive sessions.
    fn trim_output_if_needed(&mut self) {
        const MAX_OUTPUT_CHARS: usize = 200_000;
        if self.output_text.len() <= MAX_OUTPUT_CHARS {
            return;
        }
        let excess = self.output_text.len() - MAX_OUTPUT_CHARS;
        // Drop whole lines when possible so we don't start mid-glyph/line.
        let cut = self.output_text[excess..]
            .find('\n')
            .map(|i| excess + i + 1)
            .unwrap_or(excess);
        self.output_text = self.output_text[cut..].to_string();
        // Byte offsets of tool cards / selection are no longer valid after a trim.
        self.tool_cards.clear();
        self.pending_tool_cards.clear();
        self.selection = None;
    }

    pub fn end_stream(&mut self) {
        self.normalize_trailing_newlines();
    }

    fn paste_into_input(&mut self, text: &str) {
        self.delete_selected_input();
        let mut chars: Vec<char> = self.input.chars().collect();
        for (i, ch) in text.chars().enumerate() {
            chars.insert(self.input_cursor_idx + i, ch);
        }
        self.input_cursor_idx += text.chars().count();
        self.input = chars.into_iter().collect();
    }

    fn copy_output(&mut self) -> bool {
        let cleaned = clean_copied_text(&self.output_text);
        if write_clipboard(&cleaned, self) {
            self.status = "copied output".into();
            true
        } else {
            self.status = "clipboard unavailable".into();
            false
        }
    }

    pub fn copy_selection(&mut self) -> bool {
        if self.copy_workspace_selection() {
            return true;
        }
        if let Some((s, e)) = self.selection {
            let start = s.min(e);
            let end = s.max(e);
            if start < end {
                let selected_raw = &self.output_text[start..end];
                let cleaned = clean_copied_text(selected_raw);
                if !cleaned.is_empty() {
                    if write_clipboard(&cleaned, self) {
                        self.status = "copied selection".into();
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Copy the workspace path (full path when the path region is selected).
    pub fn copy_workspace_selection(&mut self) -> bool {
        let Some((s, e)) = self.workspace_selection else {
            return false;
        };
        let start = s.min(e);
        let end = s.max(e);
        if start >= end {
            return false;
        }
        let width = self.workspace_area.get().width;
        let (prefix, shown) = self.workspace_bar_parts(width);
        let prefix_len = prefix.chars().count();
        // Prefer the real absolute path whenever the selection touches the path.
        let text = if end > prefix_len {
            self.workspace_path.clone()
        } else {
            let bar: String = format!("{prefix}{shown}");
            let bar_chars: Vec<char> = bar.chars().collect();
            let end = end.min(bar_chars.len());
            let start = start.min(end);
            if start >= end {
                return false;
            }
            bar_chars[start..end].iter().collect::<String>().trim().to_string()
        };
        if text.is_empty() {
            return false;
        }
        if write_clipboard(&text, self) {
            self.status = "copied workspace path".into();
            true
        } else {
            false
        }
    }

    fn workspace_bar_parts(&self, width: u16) -> (String, String) {
        let prefix = " Workspace ".to_string();
        let path = self.workspace_path.clone();
        let available = width.saturating_sub(prefix.len() as u16).saturating_sub(1) as usize;
        let shown = if available == 0 {
            String::new()
        } else if path.chars().count() <= available {
            path
        } else if available <= 1 {
            "…".into()
        } else {
            let keep = available.saturating_sub(1);
            let suffix: String = path
                .chars()
                .rev()
                .take(keep)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            format!("…{suffix}")
        };
        (prefix, shown)
    }

    fn workspace_contains(&self, x: u16, y: u16) -> bool {
        let area = self.workspace_area.get();
        area.width > 0
            && x >= area.x
            && x < area.x.saturating_add(area.width)
            && y >= area.y
            && y < area.y.saturating_add(area.height.max(1))
    }

    /// Map a screen column on the workspace bar to a char index in the bar text.
    fn map_workspace_col_to_idx(&self, x: u16) -> Option<usize> {
        let area = self.workspace_area.get();
        if area.width == 0 || !self.workspace_contains(x, area.y) {
            return None;
        }
        let (prefix, shown) = self.workspace_bar_parts(area.width);
        let bar_len = prefix.chars().count() + shown.chars().count();
        if bar_len == 0 {
            return None;
        }
        let col = x.saturating_sub(area.x) as usize;
        Some(col.min(bar_len.saturating_sub(1)))
    }

    fn paste_from_clipboard(&mut self) -> bool {
        let local_text = arboard::Clipboard::new()
            .ok()
            .and_then(|mut cb| cb.get_text().ok());
        if let Some(text) = local_text {
            self.paste_into_input(&text);
            true
        } else if !self.yank_buffer.is_empty() {
            let text = self.yank_buffer.clone();
            self.paste_into_input(&text);
            true
        } else {
            false
        }
    }

    pub fn get_input_selection_range(&self) -> Option<(usize, usize)> {
        if let Some(start) = self.input_selection_start {
            let end = self.input_cursor_idx;
            Some((start.min(end), start.max(end)))
        } else {
            None
        }
    }

    pub fn delete_selected_input(&mut self) -> bool {
        if let Some((start, end)) = self.get_input_selection_range() {
            let chars: Vec<char> = self.input.chars().collect();
            let mut new_chars = Vec::new();
            new_chars.extend_from_slice(&chars[..start]);
            new_chars.extend_from_slice(&chars[end..]);
            self.input = new_chars.into_iter().collect();
            self.input_cursor_idx = start;
            self.input_selection_start = None;
            true
        } else {
            false
        }
    }

    /// Number of wrapped lines in the (folded) transcript, used for scroll math.
    fn wrapped_line_count(&self, width: usize) -> usize {
        if width == 0 {
            return 0;
        }
        let (folded, _) = self.fold();
        Paragraph::new(folded.as_str())
            .wrap(Wrap { trim: false })
            .line_count(width as u16) as usize
    }

    /// Build the displayed transcript. Collapsed tool detail stays off
    /// `output_text` and is shown as a one-line placeholder; expanded cards
    /// inject their stored detail under the header.
    ///
    /// Every injected block (placeholder or expanded detail) is recorded as a
    /// `FoldRegion` so folded→original mapping stays valid. Skipping that
    /// region caused panics at `output_text[os..oe]` after expand.
    fn fold(&self) -> (String, Vec<FoldRegion>) {
        let mut folded = String::with_capacity(self.output_text.len());
        let mut regions = Vec::new();
        let mut last = 0usize;
        for card in self.tool_cards.iter() {
            if !card.completed || card.hidden {
                continue;
            }
            let body_start = char_boundary_at_or_before(&self.output_text, card.body_start);
            let body_end = char_boundary_at_or_before(&self.output_text, card.body_end);
            if body_start < last || body_end < body_start || body_start > self.output_text.len() {
                continue;
            }
            folded.push_str(&self.output_text[last..body_start]);
            // Collapsed: header line alone (no "click to expand" clutter).
            // Expanded: inject stored detail under the header.
            if card.detail.trim().is_empty() || card.collapsed {
                last = body_end;
                continue;
            }
            let injected = card.detail.trim_end().to_string();
            let fs = folded.len();
            folded.push_str(&injected);
            folded.push('\n');
            regions.push(FoldRegion {
                folded_start: fs,
                folded_end: folded.len(),
                // Detail lives on the card, not in output_text; keep an empty
                // original span so later text maps correctly.
                orig_start: body_start,
                orig_end: body_end,
            });
            last = body_end;
        }
        if last < self.output_text.len() {
            folded.push_str(&self.output_text[last..]);
        }
        (folded, regions)
    }

    /// Translate a folded byte offset back to an `output_text` byte offset.
    fn map_folded_to_orig(&self, regions: &[FoldRegion], fidx: usize) -> usize {
        let mut delta = 0isize;
        for r in regions {
            if fidx < r.folded_start {
                break;
            }
            if fidx < r.folded_end {
                // Injected placeholder/detail has no 1:1 bytes in output_text.
                return r.orig_start.min(self.output_text.len());
            }
            delta += (r.orig_end as isize - r.orig_start as isize)
                - (r.folded_end as isize - r.folded_start as isize);
        }
        let mapped = (fidx as isize + delta).max(0) as usize;
        mapped.min(self.output_text.len())
    }

    /// If `fidx` lies inside a collapsed body's placeholder, returns the original
    /// body start (used as the selection base index for the placeholder line).
    fn folded_placeholder_orig(&self, regions: &[FoldRegion], fidx: usize) -> Option<usize> {
        for r in regions {
            if fidx >= r.folded_start && fidx < r.folded_end {
                return Some(r.orig_start);
            }
            if fidx < r.folded_start {
                break;
            }
        }
        None
    }

    /// Toggle a completed tool card when `char_idx` is inside its header. Returns
    /// true when a card was toggled (callers should skip starting a selection).
    fn toggle_tool_card_at(&mut self, char_idx: usize) -> bool {
        let target = self.tool_cards.iter().position(|c| {
            c.completed
                && !c.hidden
                && !c.detail.trim().is_empty()
                && char_idx >= c.header_start
                && char_idx < c.header_end
        });
        if let Some(idx) = target {
            let card = &mut self.tool_cards[idx];
            card.collapsed = !card.collapsed;
            let glyph = if card.collapsed { "▸" } else { "▾" };
            let hs = char_boundary_at_or_before(&self.output_text, card.header_start);
            let first = self.output_text[hs..].chars().next();
            if matches!(first, Some('▾') | Some('▸')) {
                let old_len = first.unwrap().len_utf8();
                self.output_text.replace_range(hs..hs + old_len, glyph);
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    /// Erase one tool-status header line from the transcript (overwrite-same).
    fn erase_tool_card_line(&mut self, card_idx: usize) {
        let (hs, he) = {
            let card = &self.tool_cards[card_idx];
            if card.hidden {
                return;
            }
            (
                char_boundary_at_or_before(&self.output_text, card.header_start),
                char_boundary_at_or_before(&self.output_text, card.header_end),
            )
        };
        let mut end = he;
        if end < self.output_text.len() && self.output_text.as_bytes().get(end) == Some(&b'\n') {
            end += 1;
        }
        if hs < end && end <= self.output_text.len() {
            let removed = (end - hs) as isize;
            self.output_text.replace_range(hs..end, "");
            for later in self.tool_cards.iter_mut().skip(card_idx + 1) {
                later.header_start = (later.header_start as isize - removed).max(0) as usize;
                later.header_end = (later.header_end as isize - removed).max(0) as usize;
                later.body_start = (later.body_start as isize - removed).max(0) as usize;
                later.body_end = (later.body_end as isize - removed).max(0) as usize;
            }
        }
        let card = &mut self.tool_cards[card_idx];
        card.hidden = true;
        card.header_start = hs.min(self.output_text.len());
        card.header_end = card.header_start;
        card.body_start = card.header_start;
        card.body_end = card.header_start;
        card.collapsed = true;
        card.detail.clear();
    }

    /// Keep at most `TOOL_STATUS_VISIBLE_MAX` tool-status lines. Prefer erasing
    /// older successful cards first so failures stay visible longer.
    fn prune_tool_status_window(&mut self) {
        loop {
            let visible: Vec<usize> = self
                .tool_cards
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.hidden)
                .map(|(i, _)| i)
                .collect();
            if visible.len() <= TOOL_STATUS_VISIBLE_MAX {
                break;
            }
            let victim = visible
                .iter()
                .copied()
                .find(|&i| {
                    let c = &self.tool_cards[i];
                    c.completed && !c.is_error
                })
                .or_else(|| {
                    visible.iter().copied().find(|&i| self.tool_cards[i].completed)
                });
            let Some(idx) = victim else {
                break;
            };
            self.erase_tool_card_line(idx);
        }
    }

    fn push_history(&mut self, entry: &str) {
        if self.input_history.last().map(|l| l.as_str()) == Some(entry) {
            return;
        }
        self.input_history.push(entry.to_string());
        if self.input_history.len() > 200 {
            self.input_history.remove(0);
        }
        self.history_index = None;
    }

    fn history_back(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        self.history_index = Some(match self.history_index {
            Some(i) if i > 0 => i - 1,
            Some(_) => 0,
            None => self.input_history.len() - 1,
        });
        if let Some(i) = self.history_index {
            self.set_input_text(self.input_history[i].clone());
        }
    }

    fn history_forward(&mut self) {
        match self.history_index {
            Some(i) if i + 1 < self.input_history.len() => {
                self.history_index = Some(i + 1);
                self.set_input_text(self.input_history[i + 1].clone());
            }
            Some(_) => {
                self.history_index = None;
                self.set_input_text(String::new());
            }
            None => {}
        }
    }

    fn set_input_text(&mut self, text: String) {
        self.input = text;
        self.input_cursor_idx = self.input.chars().count();
        self.input_selection_start = None;
    }

    fn move_cursor_vertically(&mut self, delta: isize) {
        let (row, col) = self.get_input_cursor_row_col();
        let chars: Vec<char> = self.input.chars().collect();
        let mut line_starts = vec![0usize];
        for (i, c) in chars.iter().enumerate() {
            if *c == '\n' {
                line_starts.push(i + 1);
            }
        }
        let target = row as isize + delta;
        if target < 0 || target as usize >= line_starts.len() {
            return;
        }
        let start = line_starts[target as usize];
        let end = line_starts
            .get(target as usize + 1)
            .copied()
            .unwrap_or(chars.len());
        let new_col = col.min((end - start) as u16);
        self.input_cursor_idx = start + new_col as usize;
    }

    pub fn get_styled_output_lines(&self) -> Vec<Line<'_>> {
        let mut lines = Vec::new();

        let (sel_start, sel_end) = match self.selection {
            Some((s, e)) => (s.min(e), s.max(e)),
            None => (0, 0),
        };

        let (folded, regions) = self.fold();
        let mut fidx = 0usize;
        let mut inside_code_block = false;

        for line_str in folded.split('\n') {
            let fls = fidx;
            let fle = fls + line_str.len();
            fidx = fle + 1;

            if let Some(orig_body_start) = self.folded_placeholder_orig(&regions, fls) {
                let line_with_sel = parse_line_markdown(
                    line_str,
                    orig_body_start,
                    sel_start,
                    sel_end,
                    false,
                    true,
                    THEME.text_muted,
                );
                lines.push(line_with_sel);
                continue;
            }

            let mut os = self.map_folded_to_orig(&regions, fls);
            let mut oe = self.map_folded_to_orig(&regions, fle);
            os = char_boundary_at_or_before(&self.output_text, os.min(self.output_text.len()));
            oe = char_boundary_at_or_before(&self.output_text, oe.min(self.output_text.len()));
            if os > oe {
                std::mem::swap(&mut os, &mut oe);
            }
            // Prefer the folded line text when mapping is empty/ambiguous so a
            // bad fold region cannot panic the UI thread.
            let orig_line = if os < oe {
                &self.output_text[os..oe]
            } else {
                line_str
            };

            let trimmed = orig_line.trim();
            if trimmed.starts_with("```") {
                inside_code_block = !inside_code_block;
                let line_with_sel = parse_line_markdown(
                    orig_line,
                    os,
                    sel_start,
                    sel_end,
                    false,
                    true,
                    THEME.text_muted,
                );
                lines.push(line_with_sel);
            } else {
                let mut line_with_sel = parse_line_markdown(
                    orig_line,
                    os,
                    sel_start,
                    sel_end,
                    inside_code_block,
                    false,
                    THEME.text,
                );
                if inside_code_block {
                    add_line_bg(&mut line_with_sel, THEME.code_bg);
                }
                lines.push(line_with_sel);
            }
        }
        lines
    }

    pub fn get_styled_input_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let (sel_start, sel_end) = match self.get_input_selection_range() {
            Some((s, e)) => (s, e),
            None => (0, 0),
        };

        let text = &self.input;
        let mut current_line_spans = Vec::new();
        let chars: Vec<char> = text.chars().collect();

        for (idx, &c) in chars.iter().enumerate() {
            if c == '\n' {
                lines.push(Line::from(current_line_spans));
                current_line_spans = Vec::new();
            } else {
                let is_selected = idx >= sel_start && idx < sel_end;
                let style = if is_selected {
                    Style::default().bg(THEME.selection_bg).fg(THEME.text)
                } else {
                    Style::default().fg(THEME.text)
                };
                current_line_spans.push(Span::styled(c.to_string(), style));
            }
        }
        lines.push(Line::from(current_line_spans));

        lines
    }

    pub fn get_input_cursor_row_col(&self) -> (u16, u16) {
        let chars: Vec<char> = self.input.chars().collect();
        let mut row = 0;
        let mut col = 0;
        for (idx, &c) in chars.iter().enumerate() {
            if idx >= self.input_cursor_idx {
                break;
            }
            if c == '\n' {
                row += 1;
                col = 0;
            } else {
                col += 1;
            }
        }
        (row, col)
    }

    pub fn map_coordinates_to_char_idx(&self, x: u16, y: u16) -> Option<usize> {
        let area = self.last_output_area.get();
        if area.width <= 2 || area.height <= 2 {
            return None;
        }
        let inner_x = area.x + 1;
        let inner_y = area.y + 1;
        let inner_w = area.width - 2;
        let inner_h = area.height - 2;

        if x < inner_x || x >= inner_x + inner_w || y < inner_y || y >= inner_y + inner_h {
            return None;
        }

        let scroll_y = self.output_scroll_y(area.width, area.height);
        let wrapped_line_idx = (y - inner_y) + scroll_y;

        let (folded, regions) = self.fold();
        let wrapped_lines = wrap_text(&folded, inner_w as usize);
        if (wrapped_line_idx as usize) < wrapped_lines.len() {
            let range = &wrapped_lines[wrapped_line_idx as usize];
            let col = (x - inner_x) as usize;

            let line_sub = &folded[range.start..range.end];
            let orig_start = self.map_folded_to_orig(&regions, range.start);
            // A folded placeholder does not have a one-to-one byte mapping
            // to the original body. Return its known safe boundary instead of
            // producing an offset inside a UTF-8 glyph or the hidden body.
            if self
                .folded_placeholder_orig(&regions, range.start)
                .is_some()
            {
                return Some(orig_start);
            }

            // `col` is a terminal column, while Rust string offsets are bytes.
            // Never approximate an offset with `b_idx + 1`: that can land in
            // the middle of a multi-byte glyph such as `▾`.
            let byte_offset = line_sub
                .char_indices()
                .nth(col)
                .map(|(byte_idx, _)| byte_idx)
                .unwrap_or(line_sub.len());
            Some(orig_start + byte_offset)
        } else {
            None
        }
    }

    pub fn select_word_at(&mut self, char_idx: usize) {
        let text = &self.output_text;
        if char_idx >= text.len() {
            return;
        }

        let mut word_start = char_idx;
        while word_start > 0 {
            let prev_char = text[..word_start].chars().next_back();
            if let Some(c) = prev_char {
                if c.is_alphanumeric() || c == '_' {
                    word_start -= c.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        let mut word_end = char_idx;
        while word_end < text.len() {
            let next_char = text[word_end..].chars().next();
            if let Some(c) = next_char {
                if c.is_alphanumeric() || c == '_' {
                    word_end += c.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        self.selection = Some((word_start, word_end));
    }

    pub fn select_line_at(&mut self, char_idx: usize) {
        let text = &self.output_text;
        if char_idx >= text.len() {
            return;
        }

        let mut line_start = char_idx;
        while line_start > 0 {
            let prev_char = text[..line_start].chars().next_back();
            if let Some(c) = prev_char {
                if c == '\n' {
                    break;
                }
                line_start -= c.len_utf8();
            } else {
                break;
            }
        }

        let mut line_end = char_idx;
        while line_end < text.len() {
            let next_char = text[line_end..].chars().next();
            if let Some(c) = next_char {
                if c == '\n' {
                    break;
                }
                line_end += c.len_utf8();
            } else {
                break;
            }
        }

        self.selection = Some((line_start, line_end));
    }

    fn current_model_index(&self) -> usize {
        self.available_models
            .iter()
            .position(|m| m == &self.model)
            .unwrap_or(self.model_picker_index)
    }

    /// Scroll offset for the transcript (accounting for borders + wrap).
    fn output_scroll_y(&self, area_width: u16, area_height: u16) -> u16 {
        let inner_width = area_width.saturating_sub(2);
        let inner_height = area_height.saturating_sub(2);
        if inner_width == 0 || inner_height == 0 {
            return 0;
        }
        // line_count is usize; ratatui scroll is u16 — clamp to avoid wrap on long sessions.
        let total_lines = self
            .wrapped_line_count(inner_width as usize)
            .min(u16::MAX as usize) as u16;
        let max_scroll = total_lines.saturating_sub(inner_height);
        self.scroll_offset.unwrap_or(max_scroll).min(max_scroll)
    }

    fn scroll_output_by(&mut self, delta: i16) {
        let area = self.last_output_area.get();
        let inner_width = area.width.saturating_sub(2);
        let inner_height = area.height.saturating_sub(2);
        let total_lines = self
            .wrapped_line_count(inner_width as usize)
            .min(u16::MAX as usize) as u16;
        let max_scroll = total_lines.saturating_sub(inner_height);
        let current = self.output_scroll_y(area.width, area.height);
        let next = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as u16).min(max_scroll)
        };
        self.scroll_offset = if next >= max_scroll { None } else { Some(next) };
    }

    fn output_contains(&self, column: u16, row: u16) -> bool {
        let area = self.last_output_area.get();
        column >= area.x
            && column < area.x.saturating_add(area.width)
            && row >= area.y
            && row < area.y.saturating_add(area.height)
    }

    pub fn open_model_picker(&mut self) -> bool {
        if self.available_models.is_empty() {
            return false;
        }
        self.model_picker_original = Some(self.model.clone());
        self.model_picker_index = self.current_model_index();
        self.show_model_picker = true;
        self.show_help = false;
        true
    }

    pub fn close_model_picker(&mut self) {
        self.show_model_picker = false;
        self.model_picker_original = None;
    }

    /// Move the highlight in the model picker without applying yet.
    pub fn move_model_picker(&mut self, delta: isize) -> Option<String> {
        if self.available_models.is_empty() {
            return None;
        }
        if !self.show_model_picker {
            self.open_model_picker();
        }
        let len = self.available_models.len() as isize;
        let next = (self.model_picker_index as isize + delta).rem_euclid(len) as usize;
        self.model_picker_index = next;
        Some(self.available_models[next].clone())
    }

    pub fn selected_picker_model(&self) -> Option<String> {
        self.available_models.get(self.model_picker_index).cloned()
    }

    pub fn cycle_model(&mut self, delta: isize) -> Option<String> {
        self.move_model_picker(delta)
    }

    /// Cycle permission mode: ask → allow → plan → ask.
    pub fn cycle_permission(&mut self, agent: &Agent) {
        let next = match self.permission_mode.as_str() {
            "ask" => "allow",
            "allow" => "plan",
            _ => "ask",
        };
        agent.set_permission_mode(next);
        self.permission_mode = next.to_string();
        self.status = format!("permission: {next}");
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let options_open = self.pending_options.is_some();
        // Grow the input band while choosing so a custom answer can wrap fully.
        let input_h = if let Some(o) = &self.pending_options {
            let approx_w = area.width.saturating_sub(4).max(10);
            let lines = o.custom_line_count(approx_w).saturating_add(2); // borders
            lines.clamp(4, 10)
        } else {
            3
        };
        // Workspace · Output · activity (executing/thinking) · Harmony · Input · shortcuts.
        // Activity sits below Output and above the Harmony identity bar.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // workspace path (top)
                Constraint::Min(5),    // output (+ options)
                Constraint::Length(1), // activity (thinking / executing / idle)
                Constraint::Length(1), // Harmony identity bar
                Constraint::Length(input_h),
                Constraint::Length(1), // shortcuts (bottom)
            ])
            .split(area);
        let workspace_area = chunks[0];
        let middle = chunks[1];
        let activity_area = chunks[2];
        let harmony_area = chunks[3];
        let input_area = chunks[4];
        let shortcuts_area = chunks[5];

        // Middle row: output transcript | todo side panel.
        let side_w = ((middle.width * self.todo_panel_pct) / 100).clamp(18, 44);
        let (content_area, side_area) = if self.show_todo_panel && middle.width > side_w + 24 {
            let split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(20), Constraint::Length(side_w)])
                .split(middle);
            (split[0], split[1])
        } else {
            (middle, Rect::default())
        };

        // When options are pending, keep transcript above and dock the picker
        // at the bottom of the same panel (no centered overlay).
        let (output_area, options_area) = if options_open {
            let row_count = self
                .pending_options
                .as_ref()
                .map(|o| o.options.len() + 1)
                .unwrap_or(1);
            let opt_h = options_inline_height(content_area.height, row_count);
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(3), Constraint::Length(opt_h)])
                .split(content_area);
            (split[0], split[1])
        } else {
            (content_area, Rect::default())
        };
        self.side_area.set(side_area);
        self.last_output_area.set(output_area);
        self.workspace_area.set(workspace_area);

        frame.render_widget(self.workspace_bar(workspace_area.width), workspace_area);

        let shortcuts = Paragraph::new(self.status_bar(shortcuts_area.width));
        frame.render_widget(shortcuts, shortcuts_area);

        let (input_row, input_col) = if let Some(o) = &self.pending_options {
            let wrap_w = input_area.width.saturating_sub(2).max(1);
            o.custom_cursor_row_col(wrap_w)
        } else {
            self.get_input_cursor_row_col()
        };
        let input_inner_h = input_area.height.saturating_sub(2);
        let input_scroll_y = input_row.saturating_sub(input_inner_h.saturating_sub(1));
        let input_inner_w = input_area.width.saturating_sub(2);
        let input_scroll_x = input_col.saturating_sub(input_inner_w.saturating_sub(1));

        // Always keep the transcript visible (including while choosing).
        let scroll_y = self.output_scroll_y(output_area.width, output_area.height);
        let output = Paragraph::new(self.get_styled_output_lines())
            .block(Block::default().borders(Borders::ALL).title(" Output "))
            .wrap(Wrap { trim: false })
            .scroll((scroll_y, 0));
        frame.render_widget(output, output_area);

        let inner_width = output_area.width.saturating_sub(2);
        let inner_height = output_area.height.saturating_sub(2);
        let total_lines = self
            .wrapped_line_count(inner_width as usize)
            .min(u16::MAX as usize) as u16;
        let max_scroll = total_lines.saturating_sub(inner_height);
        if max_scroll > 0 {
            let mut scrollbar_state = ScrollbarState::new(max_scroll as usize)
                .position(scroll_y.min(max_scroll) as usize);
            let scrollbar = Scrollbar::default()
                .orientation(ScrollbarOrientation::VerticalRight)
                .thumb_style(Style::default().fg(THEME.text_accent))
                .track_style(Style::default().fg(THEME.surface_alt));
            frame.render_stateful_widget(scrollbar, output_area, &mut scrollbar_state);
        }

        if side_area.width > 0 {
            self.render_todo_panel(frame, side_area);
        }

        if options_open && options_area.height > 0 {
            self.render_options_picker(frame, options_area);
        }

        let input_block =
            |title: &'static str| Block::default().borders(Borders::ALL).title(title);
        let input = if let Some(pa) = &self.pending_approval {
            let is_plan = self.permission_mode == "plan";
            let title = if is_plan {
                " Plan — approve proposal? "
            } else {
                " Approval Required "
            };
            let verb = if is_plan { "Propose" } else { "Allow" };
            let hint = if is_plan {
                "  [y execute · n/Esc skip]"
            } else {
                "  [y allow · n/Esc deny]"
            };
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!("⚠ {verb} "),
                    Style::default()
                        .fg(THEME.warning)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}({})", pa.tool_name, pa.arguments),
                    Style::default().fg(THEME.text),
                ),
                Span::styled(hint, Style::default().fg(THEME.text_muted)),
            ]))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(THEME.warning)),
            )
        } else if let Some(o) = &self.pending_options {
            // Full custom-answer editor lives in the input band (wrap + scroll).
            let custom_selected = o.custom_selected();
            let title = if custom_selected {
                " Your answer (type freely · ←/→ move · Enter confirm · Esc dismiss) "
            } else {
                " Choice — Enter confirm · or type to write your own "
            };
            let body = if custom_selected || !o.custom.is_empty() {
                if o.custom.is_empty() {
                    Paragraph::new(Line::from(vec![Span::styled(
                        "Type your own answer…",
                        Style::default().fg(THEME.text_muted),
                    )]))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(title)
                            .border_style(Style::default().fg(THEME.text_accent)),
                    )
                    .wrap(Wrap { trim: false })
                } else {
                    Paragraph::new(o.custom.as_str())
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .title(title)
                                .border_style(Style::default().fg(THEME.text_accent)),
                        )
                        .wrap(Wrap { trim: false })
                        .scroll((input_scroll_y, 0))
                }
            } else {
                let selected_label = o
                    .options
                    .get(o.selected)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                Paragraph::new(Line::from(vec![
                    Span::styled("Selected: ", Style::default().fg(THEME.text_muted)),
                    Span::styled(
                        truncate_str(selected_label, input_area.width.saturating_sub(14) as usize),
                        Style::default()
                            .fg(THEME.text)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(title)
                        .border_style(Style::default().fg(THEME.text_accent)),
                )
            };
            body
        } else if self.input.is_empty() {
            Paragraph::new(Line::from(vec![Span::styled(
                "Type a message… (Enter send · Shift+Enter newline · ↑/↓ history)",
                Style::default().fg(THEME.text_muted),
            )]))
            .block(input_block(" Input "))
        } else {
            Paragraph::new(self.get_styled_input_lines())
                .block(input_block(" Input "))
                .scroll((input_scroll_y, input_scroll_x))
        };
        frame.render_widget(input, input_area);

        let activity_style = if self.status == "idle" {
            Style::default().fg(THEME.success)
        } else {
            Style::default()
                .fg(THEME.warning)
                .add_modifier(Modifier::BOLD)
        };
        let spinner = if self.streaming {
            let frame_idx = (self.frame % SPINNER_FRAMES.len() as u64) as usize;
            format!("{} ", SPINNER_FRAMES[frame_idx])
        } else {
            String::new()
        };
        // Activity row: executing / thinking / idle — below Output, above Harmony.
        let activity = Paragraph::new(Line::from(vec![
            Span::styled(
                " Activity ",
                Style::default()
                    .fg(THEME.text_accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{spinner}{}", self.status), activity_style),
        ]));
        frame.render_widget(activity, activity_area);

        // Harmony identity bar (no activity text — that lives in the row above).
        let harmony = Paragraph::new(Line::from(vec![
            Span::styled(
                " Harmony ",
                Style::default()
                    .fg(THEME.text_accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" | "),
            Span::styled(
                format!("{} · {}", self.provider, self.model),
                Style::default().fg(THEME.warning),
            ),
            Span::raw(" | "),
            Span::styled(
                format!(
                    "session: {}",
                    &self.session_id[..8.min(self.session_id.len())]
                ),
                Style::default().fg(THEME.text_muted),
            ),
        ]));
        frame.render_widget(harmony, harmony_area);

        if self.show_help {
            self.render_help(frame, area);
        }

        if self.show_model_picker {
            self.render_model_picker(frame, area);
        }

        // Place blinking terminal cursor in the main input, or in the custom-answer band.
        if self.pending_approval.is_none() {
            let show_cursor = self.pending_options.is_none()
                || self
                    .pending_options
                    .as_ref()
                    .is_some_and(|o| o.custom_selected() || !o.custom.is_empty());
            if show_cursor {
                let cursor_x = input_area.x + 1 + input_col.saturating_sub(input_scroll_x);
                let cursor_y = input_area.y + 1 + input_row.saturating_sub(input_scroll_y);
                frame.set_cursor_position((cursor_x, cursor_y));
            }
        }
    }

    fn render_todo_panel(&self, frame: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .todos
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let marker = if t.done { "[x]" } else { "[ ]" };
                let text = format!(
                    "{marker} {}",
                    truncate_str(&t.text, area.width.saturating_sub(3) as usize)
                );
                let base = if t.done {
                    Style::default().fg(THEME.text_muted)
                } else {
                    Style::default().fg(THEME.text)
                };
                if self.todo_focus && i == self.todo_selected {
                    ListItem::new(text).style(base.bg(THEME.surface_alt))
                } else {
                    ListItem::new(text).style(base)
                }
            })
            .collect();
        let border = if self.todo_focus {
            Style::default().fg(THEME.text_accent)
        } else {
            Style::default().fg(THEME.text_muted)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" Todos ({}) ", self.todos.len()))
            .border_style(border);
        let content = if items.is_empty() {
            vec![ListItem::new(Line::from(vec![Span::styled(
                "(empty — tell the agent to add tasks)",
                Style::default().fg(THEME.text_muted),
            )]))]
        } else {
            items
        };
        frame.render_widget(List::new(content).block(block), area);
    }

    /// Render the options list docked in `area` (bottom of the output column).
    /// The full custom answer is edited in the input band, not truncated here.
    fn render_options_picker(&self, frame: &mut Frame, area: Rect) {
        let Some(o) = &self.pending_options else {
            return;
        };
        if area.width < 10 || area.height < 3 {
            return;
        }
        let row_count = o.options.len() + 1;
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(
                " Choose · {} ",
                truncate_str(&o.prompt, (area.width as usize).saturating_sub(14).max(8))
            ))
            .title_bottom(Line::from(vec![Span::styled(
                " ↑/↓ · 1–9 · Enter · Esc · type custom below ",
                Style::default().fg(THEME.text_muted),
            )]))
            .border_style(
                Style::default()
                    .fg(THEME.text_accent)
                    .add_modifier(Modifier::BOLD),
            )
            .style(Style::default().bg(THEME.surface_alt).fg(THEME.text));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let list_rect = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: inner.height.min(row_count as u16).max(1),
        };
        self.options_area.set(list_rect);

        let max_label = list_rect.width.saturating_sub(6) as usize;
        let mut items: Vec<ListItem> = Vec::new();
        for (i, opt) in o.options.iter().enumerate() {
            let selected = i == o.selected;
            let marker = if selected { "▸ " } else { "  " };
            let label = truncate_str(opt, max_label);
            let row_style = if selected {
                Style::default()
                    .fg(THEME.on_accent)
                    .bg(THEME.text_accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(THEME.text).bg(THEME.surface_alt)
            };
            items.push(ListItem::new(Line::from(vec![
                Span::styled(format!("{marker}{}. ", i + 1), row_style),
                Span::styled(label, row_style),
            ])));
        }
        let custom_selected = o.custom_selected();
        let preview = if o.custom.is_empty() {
            "(type below)".to_string()
        } else {
            // Short preview only — full text is in the input band.
            truncate_str(&o.custom, max_label.saturating_sub(28).max(8))
        };
        let custom_style = if custom_selected {
            Style::default()
                .fg(THEME.on_accent)
                .bg(THEME.text_accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(THEME.text_muted).bg(THEME.surface_alt)
        };
        items.push(ListItem::new(Line::from(vec![
            Span::styled(
                format!(
                    "{}Type your own answer: ",
                    if custom_selected { "▸ " } else { "  " }
                ),
                custom_style,
            ),
            Span::styled(preview, custom_style),
        ])));

        frame.render_widget(
            List::new(items).style(Style::default().bg(THEME.surface_alt)),
            list_rect,
        );
    }

    /// Top bar: full workspace / folder path (left-elide only if wider than the terminal).
    /// No solid background — matches the terminal so mouse selection is readable.
    fn workspace_bar(&self, width: u16) -> Paragraph<'static> {
        let (prefix, shown) = self.workspace_bar_parts(width);
        let (sel_start, sel_end) = match self.workspace_selection {
            Some((s, e)) => (s.min(e), s.max(e)),
            None => (0, 0),
        };
        let has_sel = sel_start < sel_end;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut idx = 0usize;
        for (part, base) in [
            (
                prefix,
                Style::default()
                    .fg(THEME.text_accent)
                    .add_modifier(Modifier::BOLD),
            ),
            (shown, Style::default().fg(THEME.text)),
        ] {
            if part.is_empty() {
                continue;
            }
            let part_chars: Vec<char> = part.chars().collect();
            let part_len = part_chars.len();
            let part_end = idx + part_len;
            if !has_sel || sel_end <= idx || sel_start >= part_end {
                spans.push(Span::styled(part, base));
            } else {
                let local_sel_start = sel_start.saturating_sub(idx).min(part_len);
                let local_sel_end = sel_end.saturating_sub(idx).min(part_len);
                if local_sel_start > 0 {
                    let before: String = part_chars[..local_sel_start].iter().collect();
                    spans.push(Span::styled(before, base));
                }
                if local_sel_end > local_sel_start {
                    let mid: String = part_chars[local_sel_start..local_sel_end].iter().collect();
                    spans.push(Span::styled(
                        mid,
                        Style::default()
                            .fg(THEME.selection_fg)
                            .bg(THEME.selection_bg),
                    ));
                }
                if local_sel_end < part_len {
                    let after: String = part_chars[local_sel_end..].iter().collect();
                    spans.push(Span::styled(after, base));
                }
            }
            idx = part_end;
        }
        Paragraph::new(Line::from(spans))
    }

    fn status_bar(&self, width: u16) -> Line<'static> {
        let key_hint = if self.pending_approval.is_some() {
            if self.permission_mode == "plan" {
                " y = execute plan · n/Esc = skip "
            } else {
                " y = allow · n/Esc = deny "
            }
        } else if self.pending_options.is_some() {
            " ↑/↓ · 1–9 select · Enter confirm · Esc dismiss · type custom "
        } else if self.todo_focus {
            " ↑/↓ move · Space toggle · d delete · [ ] resize · Tab/Esc back to input "
        } else if self.streaming {
            " Ctrl+Q: quit · Esc/Ctrl+C: stop · F6/F8: mouse · Shift+Tab: perm · mouse wheel: scroll · click tool header: expand/collapse "
        } else {
            " Enter: send · Enter×2 while busy: run queue now · /goal · /stop poll · Shift+Enter: newline · Ctrl+Q: quit · /help "
        };

        let total = format_number(self.tokens_total);
        let pct = if self.context_window > 0 {
            (self.tokens_total as usize * 100) / self.context_window
        } else {
            0
        };
        let mouse_state = if self.mouse_enabled { "on" } else { "off" };
        let mut info = format!(
            "{total} tokens · {pct}% used · perm: {} · mouse: {mouse_state}",
            self.permission_mode
        );
        if self.total_cost > 0.0 {
            info.push_str(&format!(" · ${:.2}", self.total_cost));
        }

        let pad = width
            .saturating_sub(key_hint.len() as u16)
            .saturating_sub(info.len() as u16 + 2);
        let mut spans = vec![Span::styled(
            key_hint,
            Style::default().fg(THEME.text_muted),
        )];
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad as usize), Style::default()));
        }
        spans.push(Span::styled(
            info,
            Style::default().fg(if self.tokens_total > 0 {
                THEME.success
            } else {
                THEME.text_muted
            }),
        ));
        Line::from(spans)
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        let help_area = centered_rect(60, 70, area);
        let help_text = vec![
            "/help      - Show this help",
            "/model     - Open model picker (or /model <name>)",
            "/mode      - Set permission mode (/mode ask|allow|plan)",
            "/tools     - List available tools",
            "/new       - Start a fresh session",
            "/compact   - Summarize older messages",
            "/clear     - Clear output",
            "/debug     - Toggle debug mode",
            "/parallel  - Run parallel tasks (/parallel task1; task2)",
            "/ssh       - SSH commands (/ssh list, /ssh connect <alias>)",
            "/todo      - Toggle the todo panel (/todo add <task>, /todo clear)",
            "/mouse     - Toggle interactive mouse mode (F6 or F8)",
            "/workspace - Toggle workspace path restriction",
            "/resume    - Resume last session",
            "/skills    - List loaded skills",
            "/goal      - Show long-running poll/fix goal status",
            "/stop      - Cancel long-running poll/fix loop",
            "/quit      - Exit",
            "/exit      - Exit",
        ];
        let items: Vec<ListItem> = help_text.iter().map(|s| ListItem::new(*s)).collect();
        let help = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Slash Commands ")
                .style(Style::default().bg(THEME.surface)),
        );
        frame.render_widget(help, help_area);
    }

    fn render_model_picker(&self, frame: &mut Frame, area: Rect) {
        let picker_area = centered_rect(50, 40, area);
        let items: Vec<ListItem> = self
            .available_models
            .iter()
            .enumerate()
            .map(|(idx, model)| {
                let prefix = if idx == self.model_picker_index {
                    "▸ "
                } else {
                    "  "
                };
                let style = if idx == self.model_picker_index {
                    Style::default()
                        .fg(THEME.warning)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(THEME.text)
                };
                ListItem::new(format!("{prefix}{model}")).style(style)
            })
            .collect();
        let picker = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Select Model (↑/↓ or Tab, Enter apply, Esc cancel) ")
                .style(Style::default().bg(THEME.surface)),
        );
        frame.render_widget(picker, picker_area);
    }

    fn toggle_todo_panel(&mut self) {
        self.show_todo_panel = !self.show_todo_panel;
        if !self.show_todo_panel {
            self.todo_focus = false;
        }
    }

    fn resize_todo_panel(&mut self, delta: i16) {
        self.todo_panel_pct = (self.todo_panel_pct as i16 + delta).clamp(15, 55) as u16;
    }

    fn toggle_todo_at(&mut self, idx: usize) {
        if let Some(item) = self.todos.get_mut(idx) {
            item.done = !item.done;
        }
    }

    fn todo_add(&mut self, text: &str) {
        self.todos.push(TodoItem::new(text.trim().to_string()));
        self.todo_selected = self.todos.len().saturating_sub(1);
    }

    fn todo_remove_at(&mut self, idx: usize) {
        if idx < self.todos.len() {
            self.todos.remove(idx);
            self.todo_selected = self.todo_selected.min(self.todos.len().saturating_sub(1));
        }
    }

    /// Discard buffered model reasoning. Keep the status bar as the only signal
    /// ("thinking…") so the transcript stays readable.
    fn end_thought_block(&mut self) {
        let _ = self.thinking_start.take();
        let _ = std::mem::take(&mut self.current_thought);
        self.end_stream();
    }
}

/// Height of the inline options dock at the bottom of the output column.
/// `row_count` is options + the custom-answer row. Leaves room for transcript.
fn options_inline_height(content_height: u16, row_count: usize) -> u16 {
    let chrome: u16 = 3; // top border/title + bottom border/hint
    let wanted = (row_count as u16).saturating_add(chrome).max(chrome + 1);
    let max_for_transcript = content_height.saturating_sub(3); // keep ≥3 rows of output
    wanted.min(max_for_transcript).min(content_height).max(chrome.min(content_height))
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn set_model(
    agent: &std::sync::Arc<Agent>,
    session: &mut Session,
    app: &mut TuiApp,
    model: String,
) {
    agent.set_model(model.clone());
    session.model = model.clone();
    app.model = model;
    app.provider = agent.provider_name();
    app.model_price = agent.pricing();
    if let Some(idx) = app.available_models.iter().position(|m| m == &app.model) {
        app.model_picker_index = idx;
    }
}

enum CommandOutcome {
    Continue,
    Quit,
}

fn start_inflight(
    agent: &std::sync::Arc<Agent>,
    session: &Session,
    prompt: String,
    approval_resp_tx: &mut Option<UnboundedSender<bool>>,
    options_resp_tx: &mut Option<UnboundedSender<String>>,
) -> InFlight {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let (options_tx, options_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    *approval_resp_tx = Some(approval_tx);
    *options_resp_tx = Some(options_tx);
    let agent_clone = agent.clone();
    let session_snapshot = session.clone();
    let handle = tokio::spawn(async move {
        let mut s = session_snapshot;
        let result = agent_clone
            .run_turn(
                &mut s,
                prompt,
                Some(tx),
                Interactivity::new(ApprovalGate::new(approval_rx), OptionsGate::new(options_rx)),
            )
            .await;
        (s, result)
    });
    InFlight { handle, rx }
}

fn apply_agent_event(app: &mut TuiApp, event: AgentEvent) -> bool {
    match event {
        AgentEvent::Thinking => {
            app.end_stream();
            app.current_thought.clear();
            app.thinking_start = Some(Instant::now());
            app.status = "thinking...".into();
        }
        AgentEvent::ThinkingDelta { text } => {
            app.current_thought.push_str(&text);
        }
        AgentEvent::ThinkingEnd => {
            app.end_thought_block();
        }
        AgentEvent::ContentDelta { text } => {
            app.append_stream(&text, Style::default().fg(THEME.text));
        }
        AgentEvent::ToolCallStart { name, arguments } => {
            app.end_stream();
            // Keep the in-progress line tiny — full args stay out of the transcript.
            let hint = short_tool_args_hint(&name, &arguments);
            let header = if hint.is_empty() {
                format!("… {name}")
            } else {
                format!("… {name} · {hint}")
            };
            app.ensure_newline();
            let header_start = app.output_text.len();
            app.output_text.push_str(&header);
            app.output_text.push('\n');
            let header_end = header_start + header.len();
            let body_start = header_end + 1;
            let card_idx = app.tool_cards.len();
            app.tool_cards.push(ToolCard {
                header_start,
                header_end,
                body_start,
                body_end: body_start,
                summary: String::new(),
                detail: String::new(),
                collapsed: false,
                is_error: false,
                completed: false,
                hidden: false,
            });
            app.pending_tool_cards.push_back(card_idx);
            app.prune_tool_status_window();
            app.status = format!("running {name}…");
        }
        AgentEvent::ToolCallEnd {
            name,
            output,
            is_error,
        } => {
            app.end_stream();
            if let Some(card_idx) = app.pending_tool_cards.pop_front() {
                let summary = summarize_tool_output(&name, &output, is_error);
                let mut detail = format_tool_detail(&output);
                let detail_lines = detail.lines().filter(|l| !l.trim().is_empty()).count();
                // Near-empty / one-liner detail is not worth an expander.
                let expandable = detail_lines > 1
                    || (detail_lines == 1
                        && detail.trim().chars().count() > summary.chars().count().saturating_add(8));
                if !expandable {
                    detail.clear();
                }
                let mark = if is_error { "✖" } else { "✔" };
                // One-line header; detail only appears when the user expands.
                let collapse = expandable;
                let new_header = if collapse {
                    format!("▸ {mark} {name} · {summary}")
                } else {
                    format!("{mark} {name} · {summary}")
                };

                let (hs, he, already_hidden) = {
                    let card = &app.tool_cards[card_idx];
                    (
                        char_boundary_at_or_before(&app.output_text, card.header_start),
                        char_boundary_at_or_before(&app.output_text, card.header_end),
                        card.hidden,
                    )
                };
                if !already_hidden && hs < he && he <= app.output_text.len() {
                    let delta = new_header.len() as isize - (he - hs) as isize;
                    app.output_text.replace_range(hs..he, &new_header);
                    {
                        let card = &mut app.tool_cards[card_idx];
                        card.header_start = hs;
                        card.header_end = hs + new_header.len();
                        card.body_start = (card.body_start as isize + delta).max(0) as usize;
                        card.body_end = card.body_start;
                        card.summary = summary.clone();
                        card.detail = detail;
                        card.is_error = is_error;
                        card.collapsed = collapse;
                        card.completed = true;
                    }
                    for later in app.tool_cards.iter_mut().skip(card_idx + 1) {
                        later.header_start = (later.header_start as isize + delta).max(0) as usize;
                        later.header_end = (later.header_end as isize + delta).max(0) as usize;
                        later.body_start = (later.body_start as isize + delta).max(0) as usize;
                        later.body_end = (later.body_end as isize + delta).max(0) as usize;
                    }
                } else {
                    // Card was pruned while in-flight; keep summary off-transcript.
                    let card = &mut app.tool_cards[card_idx];
                    card.summary = summary;
                    card.detail = detail;
                    card.is_error = is_error;
                    card.collapsed = true;
                    card.completed = true;
                    card.hidden = true;
                }
                app.prune_tool_status_window();
            }
            app.status = if is_error {
                format!("{name} failed")
            } else {
                "idle".into()
            };
            app.trim_output_if_needed();
        }
        AgentEvent::ApprovalRequest {
            tool_name,
            arguments,
        } => {
            app.end_stream();
            let args_short = truncate_str(&arguments, 120);
            let is_plan = app.permission_mode == "plan";
            app.push_output(
                &format!(
                    "⚠ {tool_name} {}: {args_short}",
                    if is_plan {
                        "proposal"
                    } else {
                        "requires confirmation"
                    }
                ),
                Style::default().fg(THEME.warning),
            );
            app.status = if is_plan {
                "plan proposal awaiting approval (y/N)".into()
            } else {
                "awaiting approval (y/N)".into()
            };
            app.pending_approval = Some(PendingApproval {
                tool_name,
                arguments: args_short,
            });
        }
        AgentEvent::OptionsRequest { prompt, options } => {
            app.end_stream();
            app.ensure_newline();
            app.push_output(
                &format!("? {}", truncate_str(&prompt, 120)),
                Style::default().fg(THEME.text_accent),
            );
            app.pending_options = Some(OptionsState {
                prompt,
                options,
                selected: 0,
                custom: String::new(),
                custom_cursor: 0,
            });
            app.status = "choose an option".into();
        }
        AgentEvent::TodoUpdate { items } => {
            app.todos = items;
            app.todo_selected = app.todo_selected.min(app.todos.len().saturating_sub(1));
        }
        AgentEvent::Retrying {
            attempt,
            max_attempts,
            retry_in_secs,
            rate_limited,
            error,
        } => {
            app.end_stream();
            let brief = humanize_provider_error(&error);
            app.status = if rate_limited {
                format!(
                    "Rate limited — retrying in {retry_in_secs}s… ({attempt}/{max_attempts})"
                )
            } else {
                format!(
                    "Transient error — retrying in {retry_in_secs}s… ({attempt}/{max_attempts})"
                )
            };
            // One quiet status line; never dump raw provider JSON into the transcript.
            app.push_output(
                &format!("↻ {brief} — retry {attempt}/{max_attempts} in {retry_in_secs}s"),
                Style::default().fg(THEME.warning),
            );
        }
        AgentEvent::Error { message } => {
            app.end_stream();
            let clean = if message.to_ascii_lowercase().contains("rate limited") {
                message
            } else {
                humanize_provider_error(&message)
            };
            app.push_output(
                &format!("[error] {clean}"),
                Style::default().fg(THEME.error),
            );
            app.status = "error".into();
        }
        AgentEvent::TokenUsage {
            prompt,
            completion,
            total,
        } => {
            app.last_usage = Some((prompt, completion, total));
            app.tokens_total = total as u64;
            if let Some((in_price, out_price)) = app.model_price {
                let cost = (prompt as f64 * in_price + completion as f64 * out_price) / 1_000_000.0;
                app.total_cost += cost;
            }
            app.status = format!("done ({total} tokens)");
        }
        AgentEvent::Done => {
            app.end_stream();
            if app.thinking_start.is_some() || !app.current_thought.is_empty() {
                app.end_thought_block();
            }
            app.ensure_newline();
            app.output_text.push('\n');
            return true;
        }
        _ => {}
    }
    false
}

fn refresh_long_running_status(app: &mut TuiApp, session: &Session) {
    if let Some(goal) = &session.long_running_goal {
        app.status = goal.status_line(Utc::now());
    }
}

/// Schedule the next automatic poll cycle when a durable goal is still active.
fn schedule_long_running_poll(session: &mut Session, app: &mut TuiApp) {
    app.next_poll_at = None;
    let Some(goal) = session.long_running_goal.as_mut() else {
        return;
    };
    let now = Utc::now();
    if goal.cancelled {
        app.status = goal.status_line(now);
        return;
    }
    if goal.is_expired(now) {
        app.status = goal.status_line(now);
        app.push_output(
            &format!("⏱ Long-running goal ended ({})", goal.status_line(now)),
            Style::default().fg(THEME.text_muted),
        );
        return;
    }
    if app.pending_options.is_some() || app.pending_approval.is_some() {
        goal.paused = true;
        app.status = goal.status_line(now);
        return;
    }
    goal.paused = false;
    app.status = goal.status_line(now);
    app.next_poll_at =
        Some(Instant::now() + std::time::Duration::from_secs(goal.poll_interval_secs.max(30)));
}

async fn finish_inflight(
    app: &mut TuiApp,
    session: &mut Session,
    store: &SessionStore,
    mut in_flight: InFlight,
    abort: bool,
    channels: UiChannels<'_>,
) {
    *channels.approval = None;
    *channels.options = None;
    app.pending_approval = None;
    app.pending_options = None;
    app.streaming = false;
    session.todos = app.todos.clone();

    while let Ok(event) = in_flight.rx.try_recv() {
        apply_agent_event(app, event);
    }

    // Quit / Esc / Ctrl+C must return immediately: abort the task, give it a
    // brief moment to unwind, save the session, and never wait on the query.
    if abort {
        if !in_flight.handle.is_finished() {
            in_flight.handle.abort();
            app.push_output(
                "[cancelled] agent turn aborted",
                Style::default().fg(THEME.warning),
            );
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            &mut in_flight.handle,
        )
        .await;
        while let Ok(event) = in_flight.rx.try_recv() {
            apply_agent_event(app, event);
        }
        app.status = "idle".into();
        app.end_stream();
        let _ = store.save(session);
        return;
    }

    // Never block the UI forever if the agent task stalls after Done.
    let join_result =
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut in_flight.handle).await;

    match join_result {
        Ok(Ok((updated_session, result))) => {
            while let Ok(event) = in_flight.rx.try_recv() {
                apply_agent_event(app, event);
            }
            *session = updated_session;
            // The returned session is authoritative for agent-managed todos.
            // Keep the side panel in sync even if the TodoUpdate event was
            // delivered before the agent task completed.
            app.todos = session.todos.clone();
            app.todo_selected = app.todo_selected.min(app.todos.len().saturating_sub(1));
            if let Err(e) = result {
                app.push_output(&format!("Error: {e}"), Style::default().fg(THEME.error));
            }
            let _ = store.save(session);
        }
        Ok(Err(e)) => {
            app.push_output(
                &format!("Agent task failed: {e}"),
                Style::default().fg(THEME.error),
            );
            let _ = store.save(session);
        }
        Err(_) => {
            in_flight.handle.abort();
            app.push_output(
                "[timeout] agent task did not finish; aborted so UI can accept input",
                Style::default().fg(THEME.warning),
            );
            let _ = store.save(session);
        }
    }
    app.status = "idle".into();
    app.end_stream();
}

/// Pop the next non-slash queued user prompt (slash commands are skipped here).
fn take_next_user_prompt(queued: &mut VecDeque<String>) -> Option<String> {
    while let Some(prompt) = queued.pop_front() {
        if !prompt.starts_with('/') {
            return Some(prompt);
        }
        // Slash commands should not sit in the queue; drop stale ones.
    }
    None
}

fn start_prompt_turn(
    app: &mut TuiApp,
    agent: &std::sync::Arc<Agent>,
    session: &Session,
    prompt: String,
    in_flight: &mut Option<InFlight>,
    approval_resp_tx: &mut Option<UnboundedSender<bool>>,
    options_resp_tx: &mut Option<UnboundedSender<String>>,
) {
    app.end_stream();
    app.ensure_newline();
    app.output_text.push_str("> ");
    app.output_text.push_str(&prompt);
    app.output_text.push('\n');
    app.status = "thinking...".into();
    app.streaming = true;
    *in_flight = Some(start_inflight(
        agent,
        session,
        prompt,
        approval_resp_tx,
        options_resp_tx,
    ));
}

/// Abort any in-flight turn, drop the queue, save, and mark quit.
async fn abort_and_quit(
    app: &mut TuiApp,
    session: &mut Session,
    store: &SessionStore,
    in_flight: &mut Option<InFlight>,
    queued_prompts: &mut std::collections::VecDeque<String>,
    approval_resp_tx: &mut Option<UnboundedSender<bool>>,
    options_resp_tx: &mut Option<UnboundedSender<String>>,
    should_quit: &mut bool,
) {
    queued_prompts.clear();
    app.status = "saving & exiting…".into();
    if let Some(running) = in_flight.take() {
        finish_inflight(
            app,
            session,
            store,
            running,
            true,
            UiChannels {
                approval: approval_resp_tx,
                options: options_resp_tx,
            },
        )
        .await;
    } else {
        session.todos = app.todos.clone();
        let _ = store.save(session);
    }
    *should_quit = true;
}

pub async fn run_tui(
    agent: std::sync::Arc<Agent>,
    session: &mut Session,
    store: &SessionStore,
    ssh_manager: Option<std::sync::Arc<forge_ssh::SshManager>>,
    workspace: std::path::PathBuf,
    skill_loader: std::sync::Arc<forge_tool::SkillLoader>,
    available_models: Vec<String>,
) -> Result<()> {
    use crossterm::{
        event::{
            DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
            KeyModifiers,
        },
        execute,
        terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    };
    use futures::StreamExt;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;
    // Full clear so we start with a known terminal state.
    terminal.clear()?;

    let mut app = TuiApp::new(session, available_models);
    app.provider = agent.provider_name();
    app.context_window = agent.context_window();
    app.permission_mode = agent.permission_mode();
    app.restrict_to_workspace = agent.restrict_to_workspace();
    app.model_price = agent.pricing();
    app.total_cost = agent.total_cost();
    let mut in_flight: Option<InFlight> = None;
    let mut queued_prompts: VecDeque<String> = VecDeque::new();
    // UI -> agent channel for interactive tool approvals (recreated per turn).
    let mut approval_resp_tx: Option<UnboundedSender<bool>> = None;
    // UI -> agent channel for options-picker responses (recreated per turn).
    let mut options_resp_tx: Option<UnboundedSender<String>> = None;
    // Async event stream — never block a tokio worker with event::poll.
    // Blocking poll was starving the agent task after the first response on
    // single-worker / contended runtimes, which made the UI appear hung.
    let mut events = EventStream::new();
    let mut should_quit = false;
    // Resume an active durable goal from a restored session.
    schedule_long_running_poll(session, &mut app);

    let mut current_mouse_state = app.mouse_enabled;
    if current_mouse_state {
        execute!(io::stdout(), crossterm::event::EnableMouseCapture)?;
    }

    while !should_quit {
        if app.mouse_enabled != current_mouse_state {
            if app.mouse_enabled {
                execute!(io::stdout(), crossterm::event::EnableMouseCapture)?;
            } else {
                execute!(io::stdout(), crossterm::event::DisableMouseCapture)?;
            }
            current_mouse_state = app.mouse_enabled;
        }
        terminal.draw(|f| app.render(f))?;

        if let Some(ref mut running) = in_flight {
            let mut done = false;
            while let Ok(event) = running.rx.try_recv() {
                if apply_agent_event(&mut app, event) {
                    done = true;
                }
            }
            if done || running.handle.is_finished() {
                let finished = in_flight.take().expect("in_flight");
                finish_inflight(
                    &mut app,
                    session,
                    store,
                    finished,
                    false,
                    UiChannels {
                        approval: &mut approval_resp_tx,
                        options: &mut options_resp_tx,
                    },
                )
                .await;
                schedule_long_running_poll(session, &mut app);
                // Drain one queued user prompt. Slash commands should not be
                // here (they run immediately), but guard anyway.
                while let Some(prompt) = queued_prompts.pop_front() {
                    if prompt.starts_with('/') {
                        match handle_slash_command(
                            &prompt,
                            &mut app,
                            session,
                            store,
                            agent.clone(),
                            ssh_manager.as_ref(),
                            workspace.clone(),
                            skill_loader.clone(),
                        )
                        .await?
                        {
                            CommandOutcome::Quit => {
                                abort_and_quit(
                                    &mut app,
                                    session,
                                    store,
                                    &mut in_flight,
                                    &mut queued_prompts,
                                    &mut approval_resp_tx,
                                    &mut options_resp_tx,
                                    &mut should_quit,
                                )
                                .await;
                                break;
                            }
                            CommandOutcome::Continue => {}
                        }
                        continue;
                    }
                    start_prompt_turn(
                        &mut app,
                        &agent,
                        session,
                        prompt,
                        &mut in_flight,
                        &mut approval_resp_tx,
                        &mut options_resp_tx,
                    );
                    break;
                }
                // Resync ratatui's diff buffer if anything wrote to the tty mid-turn.
                let _ = terminal.clear();
                continue;
            }
        }

        tokio::select! {
            maybe = events.next() => {
                match maybe {
                    Some(Ok(event)) => {
                        if let Event::Paste(text) = &event {
                            app.paste_into_input(text);
                            continue;
                        }

                        if let Event::Mouse(mouse_event) = event {
                            if app.mouse_enabled {
                                match mouse_event.kind {
                                    crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                                        // Workspace path bar: select like output (copy full path on release).
                                        if app.workspace_contains(mouse_event.column, mouse_event.row) {
                                            if let Some(idx) = app.map_workspace_col_to_idx(mouse_event.column) {
                                                app.selection = None;
                                                app.is_selecting_mouse = false;
                                                app.is_selecting_workspace = true;
                                                app.workspace_selection = Some((idx, idx));
                                            }
                                            continue;
                                        }
                                        app.workspace_selection = None;
                                        app.is_selecting_workspace = false;
                                        // Options modal: click a list row to select it.
                                        // Ignore transcript clicks while the modal is open.
                                        if app.pending_options.is_some() {
                                            let oarea = app.options_area.get();
                                            let row_count = app
                                                .pending_options
                                                .as_ref()
                                                .map(|o| o.options.len() + 1)
                                                .unwrap_or(0);
                                            if oarea.width > 0
                                                && mouse_event.column >= oarea.x
                                                && mouse_event.column < oarea.x + oarea.width
                                                && mouse_event.row >= oarea.y
                                                && mouse_event.row < oarea.y + row_count as u16
                                            {
                                                let idx = (mouse_event.row - oarea.y) as usize;
                                                if let Some(o) = app.pending_options.as_mut() {
                                                    if idx <= o.options.len() {
                                                        o.selected = idx;
                                                    }
                                                }
                                            }
                                            continue;
                                        }
                                        // Todo side panel: click a row toggles it.
                                        if app.show_todo_panel && !app.todos.is_empty() {
                                            let sarea = app.side_area.get();
                                            if mouse_event.column >= sarea.x
                                                && mouse_event.column < sarea.x + sarea.width
                                                && mouse_event.row > sarea.y
                                                && mouse_event.row < sarea.y + 1 + app.todos.len() as u16
                                            {
                                                let idx = (mouse_event.row - (sarea.y + 1)) as usize;
                                                if idx < app.todos.len() {
                                                    app.toggle_todo_at(idx);
                                                    app.todo_selected = idx;
                                                    app.todo_focus = true;
                                                    session.todos = app.todos.clone();
                                                    let _ = store.save(session);
                                                }
                                                continue;
                                            }
                                        }
                                        if let Some(char_idx) = app.map_coordinates_to_char_idx(mouse_event.column, mouse_event.row) {
                                            // Clicking a tool-card header toggles expand/collapse instead of selecting.
                                            if app.toggle_tool_card_at(char_idx) {
                                                continue;
                                            }
                                            app.is_selecting_mouse = true;
                                            app.selection = Some((char_idx, char_idx));

                                            let now = Instant::now();
                                            let is_multi_click = if let Some((last_time, last_char_idx)) = app.double_click_state {
                                                now.duration_since(last_time).as_millis() < 400 && last_char_idx == char_idx
                                            } else {
                                                false
                                            };

                                            if is_multi_click {
                                                match app.last_click_type {
                                                    ClickType::Single => {
                                                        app.last_click_type = ClickType::Double;
                                                        app.select_word_at(char_idx);
                                                    }
                                                    ClickType::Double => {
                                                        app.last_click_type = ClickType::Triple;
                                                        app.select_line_at(char_idx);
                                                    }
                                                    ClickType::Triple => {
                                                        app.last_click_type = ClickType::Single;
                                                        app.selection = Some((char_idx, char_idx));
                                                    }
                                                }
                                            } else {
                                                app.last_click_type = ClickType::Single;
                                                app.selection = Some((char_idx, char_idx));
                                            }
                                            app.double_click_state = Some((now, char_idx));
                                        }
                                    }
                                    crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                                        if app.is_selecting_workspace {
                                            if let Some(idx) = app.map_workspace_col_to_idx(mouse_event.column) {
                                                if let Some((start, _)) = app.workspace_selection {
                                                    app.workspace_selection = Some((start, idx));
                                                }
                                            }
                                        } else if app.is_selecting_mouse {
                                            if let Some(char_idx) = app.map_coordinates_to_char_idx(mouse_event.column, mouse_event.row) {
                                                if let Some((start, _)) = app.selection {
                                                    app.selection = Some((start, char_idx));
                                                }
                                            }
                                        }
                                    }
                                    crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                                        if app.is_selecting_workspace {
                                            app.is_selecting_workspace = false;
                                            if let Some(idx) = app.map_workspace_col_to_idx(mouse_event.column) {
                                                if let Some((start, _)) = app.workspace_selection {
                                                    app.workspace_selection = Some((start, idx));
                                                }
                                            }
                                            // Click without drag: select the whole path region.
                                            if let Some((s, e)) = app.workspace_selection {
                                                if s == e {
                                                    let (prefix, shown) =
                                                        app.workspace_bar_parts(app.workspace_area.get().width);
                                                    let p = prefix.chars().count();
                                                    let end = p + shown.chars().count();
                                                    if end > p {
                                                        app.workspace_selection = Some((p, end));
                                                    }
                                                }
                                            }
                                            app.copy_selection();
                                        } else if app.is_selecting_mouse {
                                            app.is_selecting_mouse = false;
                                            if let Some(char_idx) = app.map_coordinates_to_char_idx(mouse_event.column, mouse_event.row) {
                                                if let Some((start, _)) = app.selection {
                                                    app.selection = Some((start, char_idx));
                                                }
                                            }
                                            app.copy_selection();
                                        }
                                    }
                                    crossterm::event::MouseEventKind::ScrollUp => {
                                        if app.pending_options.is_none()
                                            && app.output_contains(mouse_event.column, mouse_event.row)
                                        {
                                            app.scroll_output_by(-3);
                                        }
                                    }
                                    crossterm::event::MouseEventKind::ScrollDown => {
                                        if app.pending_options.is_none()
                                            && app.output_contains(mouse_event.column, mouse_event.row)
                                        {
                                            app.scroll_output_by(3);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }

            let Event::Key(key) = event else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            // Always leave promptly, including mid-turn or while an approval /
            // options prompt is waiting. Abort the agent and save first.
            if key.code == KeyCode::Char('q')
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                abort_and_quit(
                    &mut app,
                    session,
                    store,
                    &mut in_flight,
                    &mut queued_prompts,
                    &mut approval_resp_tx,
                    &mut options_resp_tx,
                    &mut should_quit,
                )
                .await;
                continue;
            }

            // Toggle terminal mouse capture. When disabled, the terminal
            // receives the mouse so normal drag-select and copy work; when
            // enabled, the TUI handles clicks, scrolling, and selection.
            if matches!(key.code, KeyCode::F(6) | KeyCode::F(8))
            {
                app.mouse_enabled = !app.mouse_enabled;
                app.selection = None;
                app.workspace_selection = None;
                app.is_selecting_mouse = false;
                app.is_selecting_workspace = false;
                let state = if app.mouse_enabled {
                    "interactive"
                } else {
                    "terminal select/copy"
                };
                app.push_output(
                    &format!("✔ Mouse mode: {state}"),
                    Style::default().fg(THEME.warning),
                );
                continue;
            }

                        // Terminals commonly report Shift+Tab as BackTab.
                        if key.code == KeyCode::BackTab
                            || (key.code == KeyCode::Tab
                                && key.modifiers.contains(KeyModifiers::SHIFT))
                        {
                            app.cycle_permission(&agent);
                            continue;
                        }

                        if app.show_model_picker {
                            match key.code {
                                KeyCode::Up | KeyCode::BackTab => {
                                    let _ = app.move_model_picker(-1);
                                    continue;
                                }
                                KeyCode::Down | KeyCode::Tab => {
                                    let _ = app.move_model_picker(1);
                                    continue;
                                }
                                KeyCode::Enter => {
                                    if let Some(model) = app.selected_picker_model() {
                                        set_model(&agent, session, &mut app, model.clone());
                                        app.push_output(
                                            &format!("Model set to {model}"),
                                            Style::default().fg(THEME.warning),
                                        );
                                    }
                                    app.close_model_picker();
                                    continue;
                                }
                                KeyCode::Esc => {
                                    if let Some(original) = app.model_picker_original.clone() {
                                        if original != app.model {
                                            set_model(&agent, session, &mut app, original);
                                        }
                                    }
                                    app.close_model_picker();
                                    continue;
                                }
                                _ => continue,
                            }
                        }

                        // While a tool approval is pending, the input box becomes a
                        // y/n prompt; all other keys are ignored until resolved.
                        if app.pending_approval.is_some() {
                            match key.code {
                                KeyCode::Char('y') | KeyCode::Enter => {
                                    if let Some(tx) = &approval_resp_tx {
                                        let _ = tx.send(true);
                                    }
                                    app.pending_approval = None;
                                    app.status = "thinking...".into();
                                }
                                KeyCode::Char('n') | KeyCode::Esc => {
                                    if let Some(tx) = &approval_resp_tx {
                                        let _ = tx.send(false);
                                    }
                                    app.pending_approval = None;
                                    app.status = "thinking...".into();
                                }
                                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                    if let Some(tx) = &approval_resp_tx {
                                        let _ = tx.send(false);
                                    }
                                    app.pending_approval = None;
                                    app.status = "thinking...".into();
                                }
                                _ => {}
                            }
                            continue;
                        }

                        // While an options prompt is pending, the picker owns the
                        // keyboard: ↑/↓ / 1–9 select, Enter confirms, typing edits
                        // a custom answer (full text in the input band), Esc dismisses.
                        if app.pending_options.is_some() {
                            match key.code {
                                KeyCode::Up => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        if o.selected > 0 {
                                            o.selected -= 1;
                                        }
                                    }
                                }
                                KeyCode::Down => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        if o.selected < o.options.len() {
                                            o.selected += 1;
                                        }
                                    }
                                }
                                KeyCode::Left => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        o.move_custom_cursor(-1);
                                    }
                                }
                                KeyCode::Right => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        o.move_custom_cursor(1);
                                    }
                                }
                                KeyCode::Home => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        if o.custom_selected() || !o.custom.is_empty() {
                                            o.custom_cursor = 0;
                                            o.selected = o.options.len();
                                        } else {
                                            o.selected = 0;
                                        }
                                    }
                                }
                                KeyCode::End => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        if o.custom_selected() || key.modifiers.contains(KeyModifiers::CONTROL) {
                                            o.custom_cursor = o.custom.chars().count();
                                            o.selected = o.options.len();
                                        } else {
                                            o.selected = o.options.len();
                                        }
                                    }
                                }
                                KeyCode::Enter => {
                                    let answer = app
                                        .pending_options
                                        .as_ref()
                                        .map(|o| o.text())
                                        .unwrap_or_default();
                                    if answer.trim().is_empty() {
                                        // Custom row with empty text — stay open.
                                        if let Some(o) = app.pending_options.as_mut() {
                                            o.selected = o.options.len();
                                        }
                                    } else if let Some(_o) = app.pending_options.take() {
                                        app.push_output(
                                            &format!("→ {answer}"),
                                            Style::default().fg(THEME.text_accent),
                                        );
                                        if let Some(tx) = &options_resp_tx {
                                            let _ = tx.send(answer);
                                        }
                                        app.status = "thinking...".into();
                                    }
                                }
                                KeyCode::Esc => {
                                    app.pending_options = None;
                                    options_resp_tx = None;
                                    app.push_output(
                                        "→ (dismissed)",
                                        Style::default().fg(THEME.text_muted),
                                    );
                                    app.status = "thinking...".into();
                                }
                                KeyCode::Backspace => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        o.backspace_custom();
                                    }
                                }
                                KeyCode::Delete => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        o.delete_custom();
                                    }
                                }
                                KeyCode::Char(c) if c.is_ascii_digit() => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        let n = c.to_digit(10).unwrap_or(0) as usize;
                                        // Digits select an option only when custom is empty
                                        // and the custom row is not focused for typing.
                                        if n >= 1
                                            && n <= o.options.len()
                                            && o.custom.is_empty()
                                            && !o.custom_selected()
                                        {
                                            o.selected = n - 1;
                                        } else {
                                            o.insert_custom_char(c);
                                        }
                                    }
                                }
                                KeyCode::Char(c) => {
                                    if let Some(o) = app.pending_options.as_mut() {
                                        o.insert_custom_char(c);
                                    }
                                }
                                _ => {}
                            }
                            continue;
                        }

                        match key.code {
                            KeyCode::PageUp => {
                                app.scroll_output_by(-10);
                            }
                            KeyCode::PageDown => {
                                app.scroll_output_by(10);
                            }
                            // Todo panel navigation (panel has focus).
                            KeyCode::Up if app.todo_focus => {
                                if app.todo_selected > 0 {
                                    app.todo_selected -= 1;
                                }
                            }
                            KeyCode::Down if app.todo_focus => {
                                if app.todo_selected + 1 < app.todos.len() {
                                    app.todo_selected += 1;
                                }
                            }
                            KeyCode::Char(' ') | KeyCode::Enter if app.todo_focus => {
                                app.toggle_todo_at(app.todo_selected);
                                session.todos = app.todos.clone();
                                let _ = store.save(session);
                            }
                            KeyCode::Char('d') | KeyCode::Delete if app.todo_focus => {
                                app.todo_remove_at(app.todo_selected);
                                session.todos = app.todos.clone();
                                let _ = store.save(session);
                            }
                            KeyCode::Tab | KeyCode::Esc if app.todo_focus => {
                                app.todo_focus = false;
                            }
                            KeyCode::Char('t')
                                if key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                if app.show_todo_panel && app.todo_focus {
                                    app.toggle_todo_panel();
                                } else if app.show_todo_panel {
                                    app.todo_focus = true;
                                } else {
                                    app.show_todo_panel = true;
                                    app.todo_focus = true;
                                }
                            }
                            KeyCode::Char(']') if app.todo_focus => {
                                app.resize_todo_panel(5);
                            }
                            KeyCode::Char('[') if app.todo_focus => {
                                app.resize_todo_panel(-5);
                            }
                            KeyCode::Char('c')
                                if key.modifiers.contains(KeyModifiers::CONTROL)
                                    && key.modifiers.contains(KeyModifiers::SHIFT) =>
                            {
                                app.copy_output();
                            }
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                if app.get_input_selection_range().is_some() {
                                    if let Some((s, e)) = app.get_input_selection_range() {
                                        let chars: Vec<char> = app.input.chars().collect();
                                        let selected_text: String = chars[s..e].iter().collect();
                                        write_clipboard(&selected_text, &mut app);
                                        app.status = "copied input selection".into();
                                    }
                                }
                                else if app.selection.is_some() {
                                    app.copy_selection();
                                }
                                else if in_flight.is_some() {
                                    if let Some(running) = in_flight.take() {
                                        finish_inflight(
                                            &mut app,
                                            session,
                                            store,
                                            running,
                                            true,
                                            UiChannels {
                                                approval: &mut approval_resp_tx,
                                                options: &mut options_resp_tx,
                                            },
                                        )
                                        .await;
                                    }
                                }
                                else {
                                    // Ctrl+C with nothing running: quit + save.
                                    abort_and_quit(
                                        &mut app,
                                        session,
                                        store,
                                        &mut in_flight,
                                        &mut queued_prompts,
                                        &mut approval_resp_tx,
                                        &mut options_resp_tx,
                                        &mut should_quit,
                                    )
                                    .await;
                                }
                            }
                            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                if let Some((s, e)) = app.get_input_selection_range() {
                                    let chars: Vec<char> = app.input.chars().collect();
                                    let selected_text: String = chars[s..e].iter().collect();
                                    write_clipboard(&selected_text, &mut app);
                                    app.delete_selected_input();
                                    app.status = "cut input selection".into();
                                }
                            }
                            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.paste_from_clipboard();
                            }
                            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.input_selection_start = Some(0);
                                app.input_cursor_idx = app.input.chars().count();
                            }
                            KeyCode::Left => {
                                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                                let shift = key.modifiers.contains(KeyModifiers::SHIFT);

                                if shift {
                                    if app.input_selection_start.is_none() {
                                        app.input_selection_start = Some(app.input_cursor_idx);
                                    }
                                } else {
                                    app.input_selection_start = None;
                                }

                                if ctrl {
                                    let chars: Vec<char> = app.input.chars().collect();
                                    while app.input_cursor_idx > 0 && app.input_cursor_idx <= chars.len() {
                                        app.input_cursor_idx -= 1;
                                        if app.input_cursor_idx == 0 || (chars[app.input_cursor_idx - 1] == ' ' && chars[app.input_cursor_idx] != ' ') { break; }
                                            }
                                } else {
                                    app.input_cursor_idx = app.input_cursor_idx.saturating_sub(1);
                                }
                            }
                            KeyCode::Right => {
                                let chars_len = app.input.chars().count();
                                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                                let shift = key.modifiers.contains(KeyModifiers::SHIFT);

                                if shift {
                                    if app.input_selection_start.is_none() {
                                        app.input_selection_start = Some(app.input_cursor_idx);
                                    }
                                } else {
                                    app.input_selection_start = None;
                                }

                                if ctrl {
                                    let chars: Vec<char> = app.input.chars().collect();
                                    while app.input_cursor_idx < chars_len {
                                        app.input_cursor_idx += 1;
                                        if app.input_cursor_idx == chars_len || (chars[app.input_cursor_idx] == ' ' && chars[app.input_cursor_idx - 1] != ' ') { break; }
                                            }
                                } else {
                                    if app.input_cursor_idx < chars_len {
                                        app.input_cursor_idx += 1;
                                    }
                                }
                            }
                            KeyCode::Home => {
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    if app.input_selection_start.is_none() {
                                        app.input_selection_start = Some(app.input_cursor_idx);
                                    }
                                } else {
                                    app.input_selection_start = None;
                                }
                                app.input_cursor_idx = 0;
                            }
                            KeyCode::End => {
                                let chars_len = app.input.chars().count();
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    if app.input_selection_start.is_none() {
                                        app.input_selection_start = Some(app.input_cursor_idx);
                                    }
                                } else {
                                    app.input_selection_start = None;
                                }
                                app.input_cursor_idx = chars_len;
                            }
                            KeyCode::Backspace => {
                                if !app.delete_selected_input() {
                                    if app.input_cursor_idx > 0 {
                                        let mut chars: Vec<char> = app.input.chars().collect();
                                        chars.remove(app.input_cursor_idx - 1);
                                        app.input_cursor_idx -= 1;
                                        app.input = chars.into_iter().collect();
                                    }
                                }
                            }
                            KeyCode::Delete => {
                                if !app.delete_selected_input() {
                                    let chars_len = app.input.chars().count();
                                    if app.input_cursor_idx < chars_len {
                                        let mut chars: Vec<char> = app.input.chars().collect();
                                        chars.remove(app.input_cursor_idx);
                                        app.input = chars.into_iter().collect();
                                    }
                                }
                            }
                            KeyCode::Char(c) => {
                                app.delete_selected_input();
                                let mut chars: Vec<char> = app.input.chars().collect();
                                chars.insert(app.input_cursor_idx, c);
                                app.input_cursor_idx += 1;
                                app.input = chars.into_iter().collect();
                            }
                            KeyCode::Tab => {
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    app.cycle_permission(&agent);
                                } else if let Some(model) = app.cycle_model(1) {
                                    set_model(&agent, session, &mut app, model);
                                }
                            }
                            KeyCode::Enter => {
                                // Shift+Enter inserts a newline; Enter sends.
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    app.delete_selected_input();
                                    let mut chars: Vec<char> = app.input.chars().collect();
                                    chars.insert(app.input_cursor_idx, '\n');
                                    app.input_cursor_idx += 1;
                                    app.input = chars.into_iter().collect();
                                    continue;
                                }

                                let input = app.input.trim().to_string();
                                app.input.clear();
                                app.input_cursor_idx = 0;
                                app.input_selection_start = None;

                                // Double Enter while busy: empty Enter bumps the queue
                                // (abort current turn and run the queued prompt now).
                                if input.is_empty() {
                                    if in_flight.is_some() && !queued_prompts.is_empty() {
                                        if let Some(running) = in_flight.take() {
                                            finish_inflight(
                                                &mut app,
                                                session,
                                                store,
                                                running,
                                                true,
                                                UiChannels {
                                                    approval: &mut approval_resp_tx,
                                                    options: &mut options_resp_tx,
                                                },
                                            )
                                            .await;
                                        }
                                        if let Some(prompt) = take_next_user_prompt(&mut queued_prompts)
                                        {
                                            start_prompt_turn(
                                                &mut app,
                                                &agent,
                                                session,
                                                prompt,
                                                &mut in_flight,
                                                &mut approval_resp_tx,
                                                &mut options_resp_tx,
                                            );
                                        }
                                    }
                                    continue;
                                }

                                app.push_history(&input);

                                // Slash commands always run immediately — never queue
                                // behind an in-flight agent turn (/model, /help, /exit, …).
                                if input.starts_with('/') {
                                    match handle_slash_command(
                                        &input,
                                        &mut app,
                                        session,
                                        store,
                                        agent.clone(),
                                        ssh_manager.as_ref(),
                                        workspace.clone(),
                                        skill_loader.clone(),
                                    )
                                    .await?
                                    {
                                        CommandOutcome::Quit => {
                                            abort_and_quit(
                                                &mut app,
                                                session,
                                                store,
                                                &mut in_flight,
                                                &mut queued_prompts,
                                                &mut approval_resp_tx,
                                                &mut options_resp_tx,
                                                &mut should_quit,
                                            )
                                            .await;
                                        }
                                        CommandOutcome::Continue => {}
                                    }
                                    continue;
                                }

                                if in_flight.is_some() {
                                    queued_prompts.push_back(input);
                                    app.status = format!(
                                        "queued ({}) — Enter again to run now",
                                        queued_prompts.len()
                                    );
                                    continue;
                                }

                                start_prompt_turn(
                                    &mut app,
                                    &agent,
                                    session,
                                    input,
                                    &mut in_flight,
                                    &mut approval_resp_tx,
                                    &mut options_resp_tx,
                                );
                            }
                            KeyCode::Up => {
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    continue;
                                }
                                if app.input.is_empty() {
                                    app.history_back();
                                } else {
                                    app.move_cursor_vertically(-1);
                                }
                            }
                            KeyCode::Down => {
                                if key.modifiers.contains(KeyModifiers::SHIFT) {
                                    continue;
                                }
                                if app.input.is_empty() {
                                    app.history_forward();
                                } else {
                                    app.move_cursor_vertically(1);
                                }
                            }
                            KeyCode::Esc => {
                                if in_flight.is_some() {
                                    if let Some(running) = in_flight.take() {
                                        finish_inflight(
                                            &mut app,
                                            session,
                                            store,
                                            running,
                                            true,
                                            UiChannels {
                                                approval: &mut approval_resp_tx,
                                                options: &mut options_resp_tx,
                                            },
                                        )
                                        .await;
                                    }
                                } else {
                                    app.selection = None;
                                    app.workspace_selection = None;
                                    app.is_selecting_workspace = false;
                                    app.input_selection_start = None;
                                    app.show_help = false;
                                    app.close_model_picker();
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Err(e)) => {
                        return Err(e.into());
                    }
                    None => {
                        should_quit = true;
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                app.frame = app.frame.wrapping_add(1);
            }
            _ = async {
                match app.next_poll_at {
                    Some(deadline) => {
                        tokio::time::sleep(deadline.saturating_duration_since(Instant::now())).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                // Fire only when idle and not waiting on the user.
                if in_flight.is_none()
                    && app.pending_options.is_none()
                    && app.pending_approval.is_none()
                    && queued_prompts.is_empty()
                {
                    let prompt = session
                        .long_running_goal
                        .as_ref()
                        .filter(|g| g.is_active(Utc::now()))
                        .map(|g| g.next_poll_prompt());
                    if let Some(prompt) = prompt {
                        app.next_poll_at = None;
                        start_prompt_turn(
                            &mut app,
                            &agent,
                            session,
                            prompt,
                            &mut in_flight,
                            &mut approval_resp_tx,
                            &mut options_resp_tx,
                        );
                    } else {
                        schedule_long_running_poll(session, &mut app);
                    }
                } else {
                    // Busy / blocked: reschedule once free (finish_inflight also schedules).
                    if app.pending_options.is_some() || app.pending_approval.is_some() {
                        if let Some(goal) = session.long_running_goal.as_mut() {
                            goal.paused = true;
                            app.status = goal.status_line(Utc::now());
                        }
                        app.next_poll_at = None;
                    }
                }
            }
        }
    }

    if let Some(running) = in_flight.take() {
        finish_inflight(
            &mut app,
            session,
            store,
            running,
            true,
            UiChannels {
                approval: &mut approval_resp_tx,
                options: &mut options_resp_tx,
            },
        )
        .await;
    }
    session.todos = app.todos.clone();
    let _ = store.save(session);

    if current_mouse_state {
        let _ = execute!(io::stdout(), crossterm::event::DisableMouseCapture);
    }
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

async fn handle_slash_command(
    input: &str,
    app: &mut TuiApp,
    session: &mut Session,
    store: &SessionStore,
    agent: std::sync::Arc<Agent>,
    ssh_manager: Option<&std::sync::Arc<forge_ssh::SshManager>>,
    workspace: std::path::PathBuf,
    skill_loader: std::sync::Arc<forge_tool::SkillLoader>,
) -> Result<CommandOutcome> {
    use crate::commands::SlashCommand;
    let cmd = SlashCommand::parse(input);
    match cmd {
        SlashCommand::Help => {
            app.show_help = true;
        }
        SlashCommand::Clear => {
            app.output_text.clear();
        }
        SlashCommand::Model(args) => {
            if let Some(model) = args {
                if !app.available_models.is_empty()
                    && !app.available_models.iter().any(|m| m == &model)
                {
                    app.push_output(
                        &format!(
                            "Unknown model '{model}'. Available: {}",
                            app.available_models.join(", ")
                        ),
                        Style::default().fg(THEME.error),
                    );
                } else {
                    set_model(&agent, session, app, model.clone());
                    app.push_output(
                        &format!("Model set to {model}"),
                        Style::default().fg(THEME.warning),
                    );
                }
            } else if app.open_model_picker() {
                app.status = format!(
                    "select model ({}/{})",
                    app.model_picker_index + 1,
                    app.available_models.len()
                );
            } else {
                app.push_output(
                    &format!(
                        "Current model: {}. No alternate models are configured for this session.",
                        app.model
                    ),
                    Style::default().fg(THEME.warning),
                );
            }
        }
        SlashCommand::Mode(args) => {
            let Some(mode) = args else {
                app.push_output(
                    &format!("Permission mode: {} (ask|allow|plan)", app.permission_mode),
                    Style::default().fg(THEME.warning),
                );
                return Ok(CommandOutcome::Continue);
            };
            if !matches!(mode.as_str(), "ask" | "allow" | "plan") {
                app.push_output(
                    "Usage: /mode ask|allow|plan",
                    Style::default().fg(THEME.error),
                );
            } else {
                agent.set_permission_mode(&mode);
                app.permission_mode = mode.clone();
                app.push_output(
                    &format!("Permission mode: {mode}"),
                    Style::default().fg(THEME.success),
                );
            }
        }
        SlashCommand::Tools => {
            let tools = agent.tool_names().join(", ");
            app.push_output(&format!("Tools: {tools}"), Style::default().fg(THEME.info));
        }
        SlashCommand::Resume => {
            if let Ok(Some(s)) = store.latest() {
                *session = s;
                app.session_id = session.id.clone();
                app.model = session.model.clone();
                app.push_output("Resumed last session", Style::default().fg(THEME.success));
            } else {
                app.push_output("No session to resume", Style::default().fg(THEME.error));
            }
        }
        SlashCommand::Ssh(args) => {
            if let Some(mgr) = ssh_manager {
                handle_ssh_command(args, app, mgr).await;
            } else {
                app.push_output("SSH not configured", Style::default().fg(THEME.error));
            }
        }
        SlashCommand::Debug => {
            app.push_output(
                "Debug mode: use `forge debug analyze <log>` or `forge debug start`",
                Style::default().fg(THEME.warning),
            );
        }
        SlashCommand::Parallel(tasks) => {
            if tasks.is_empty() {
                app.push_output(
                    "Usage: /parallel task1; task2; task3",
                    Style::default().fg(THEME.warning),
                );
            } else {
                app.push_output(
                    &format!("Running {} parallel tasks...", tasks.len()),
                    Style::default().fg(THEME.accent_alt),
                );
                app.status = "parallel...".into();

                let executor =
                    forge_parallel::ParallelExecutor::new(agent.clone(), workspace, agent.model());
                match executor.run_parallel(tasks).await {
                    Ok(results) => {
                        for task in results {
                            let status = match task.status {
                                forge_parallel::TaskStatus::Completed => "[ok]",
                                forge_parallel::TaskStatus::Failed => "[fail]",
                                _ => "[..]",
                            };
                            app.push_output(
                                &format!("{status} {}", task.description),
                                Style::default().fg(THEME.accent_alt),
                            );
                            if let Some(result) = task.result {
                                let truncated = if result.len() > 300 {
                                    format!("{}...", &result[..300])
                                } else {
                                    result
                                };
                                app.push_output(&truncated, Style::default().fg(THEME.text_muted));
                            }
                        }
                        app.status = "idle".into();
                    }
                    Err(e) => {
                        app.push_output(
                            &format!("Parallel execution failed: {e}"),
                            Style::default().fg(THEME.error),
                        );
                        app.status = "idle".into();
                    }
                }
            }
        }
        SlashCommand::Todo(args) => {
            if args.is_empty() {
                app.toggle_todo_panel();
                let state = if app.show_todo_panel {
                    "shown"
                } else {
                    "hidden"
                };
                app.push_output(
                    &format!("Todo panel {state} (Ctrl+T toggles)"),
                    Style::default().fg(THEME.warning),
                );
            } else {
                match args[0].as_str() {
                    "add" => {
                        let text = args[1..].join(" ");
                        if text.is_empty() {
                            app.push_output(
                                "Usage: /todo add <task>",
                                Style::default().fg(THEME.warning),
                            );
                        } else {
                            app.todo_add(&text);
                            session.todos = app.todos.clone();
                            let _ = store.save(session);
                            app.push_output(
                                &format!("Added todo: {text}"),
                                Style::default().fg(THEME.success),
                            );
                        }
                    }
                    "clear" => {
                        let n = app.todos.len();
                        app.todos.clear();
                        session.todos = app.todos.clone();
                        let _ = store.save(session);
                        app.push_output(
                            &format!("Cleared {n} todos"),
                            Style::default().fg(THEME.warning),
                        );
                    }
                    other => app.push_output(
                        &format!("Unknown todo op: {other} (add, clear)"),
                        Style::default().fg(THEME.error),
                    ),
                }
            }
        }
        SlashCommand::Skills => {
            let names = skill_loader.names();
            if names.is_empty() {
                app.push_output(
                    "No skills loaded. Set [tools].skills_dir in config.",
                    Style::default().fg(THEME.warning),
                );
            } else {
                app.push_output(
                    &format!("Skills: {}", names.join(", ")),
                    Style::default().fg(THEME.info),
                );
            }
        }
        SlashCommand::ToggleMouse => {
            app.mouse_enabled = !app.mouse_enabled;
            let state = if app.mouse_enabled {
                "enabled"
            } else {
                "disabled"
            };
            app.push_output(
                &format!("✔ Mouse capture and app-owned text selection {}", state),
                Style::default().fg(THEME.warning),
            );
        }
        SlashCommand::ToggleWorkspaceRestriction => {
            app.restrict_to_workspace = agent.toggle_restrict_to_workspace();
            let state = if app.restrict_to_workspace {
                "restricted to workspace"
            } else {
                "workspace restriction disabled"
            };
            app.push_output(
                &format!("✔ File path mode: {state}"),
                Style::default().fg(THEME.warning),
            );
        }
        SlashCommand::New => {
            let (new_session, new_id) = {
                let fresh = Session::new(session.workspace.clone(), session.model.clone());
                let new_id = fresh.id.clone();
                (fresh, new_id)
            };
            *session = new_session;
            app.session_id = new_id;
            app.workspace_path = session.workspace.display().to_string();
            app.output_text.clear();
            app.tool_cards.clear();
            app.selection = None;
            app.workspace_selection = None;
            app.scroll_offset = None;
            app.push_output("New session started", Style::default().fg(THEME.success));
        }
        SlashCommand::Compact => {
            if session.messages.len() < 20 {
                app.push_output(
                    "Session too short to compact (need 20+ messages)",
                    Style::default().fg(THEME.warning),
                );
            } else {
                let dropped = session.messages.len() - 10;
                session.messages.drain(..dropped);
                app.push_output(
                    &format!("Compacted session (dropped {dropped} oldest messages)"),
                    Style::default().fg(THEME.warning),
                );
            }
        }
        SlashCommand::Stop => {
            app.next_poll_at = None;
            if let Some(goal) = session.long_running_goal.as_mut() {
                goal.cancelled = true;
                goal.paused = false;
                let line = goal.status_line(Utc::now());
                app.status = line.clone();
                app.push_output(
                    &format!("⏹ {line}"),
                    Style::default().fg(THEME.warning),
                );
            } else {
                app.push_output(
                    "No active long-running poll/fix goal",
                    Style::default().fg(THEME.text_muted),
                );
            }
            let _ = store.save(session);
        }
        SlashCommand::Goal => {
            refresh_long_running_status(app, session);
            if let Some(goal) = &session.long_running_goal {
                app.push_output(
                    &format!(
                        "🎯 {}\n   criteria: {}\n   interval: {}s · ends {} UTC · cycle {}\n   paused={} cancelled={}",
                        goal.goal.chars().take(200).collect::<String>(),
                        goal.success_criteria,
                        goal.poll_interval_secs,
                        goal.ends_at.format("%Y-%m-%d %H:%M"),
                        goal.cycle,
                        goal.paused,
                        goal.cancelled,
                    ),
                    Style::default().fg(THEME.info),
                );
            } else {
                app.push_output(
                    "No long-running goal on this session. Ask to poll/keep fixing for N hours to start one.",
                    Style::default().fg(THEME.text_muted),
                );
            }
        }
        SlashCommand::Quit => {
            return Ok(CommandOutcome::Quit);
        }
        SlashCommand::Unknown(cmd) => {
            app.push_output(
                &format!("Unknown command: {cmd}. Try /help"),
                Style::default().fg(THEME.error),
            );
        }
    }
    Ok(CommandOutcome::Continue)
}

async fn handle_ssh_command(args: Vec<String>, app: &mut TuiApp, mgr: &forge_ssh::SshManager) {
    if args.is_empty() || args[0] == "list" {
        let hosts: Vec<String> = mgr
            .list_hosts()
            .iter()
            .map(|h| format!("{} -> {}@{}:{}", h.alias, h.user, h.host, h.port))
            .collect();
        app.push_output(
            &format!("SSH hosts:\n{}", hosts.join("\n")),
            Style::default().fg(THEME.info),
        );
        return;
    }
    if args[0] == "connect" && args.len() > 1 {
        match mgr.connect(&args[1]).await {
            Ok(info) => app.push_output(
                &format!("Connected to {} ({}@{})", info.alias, info.user, info.host),
                Style::default().fg(THEME.success),
            ),
            Err(e) => app.push_output(
                &format!("Connection failed: {e}"),
                Style::default().fg(THEME.error),
            ),
        }
        return;
    }
    if args[0] == "exec" && args.len() > 2 {
        match mgr.exec(&args[1], &args[2..].join(" ")).await {
            Ok(out) => app.push_output(&out, Style::default().fg(THEME.text)),
            Err(e) => app.push_output(
                &format!("SSH exec failed: {e}"),
                Style::default().fg(THEME.error),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_split_into_link_spans() {
        let mut spans = Vec::new();
        push_text_with_urls(
            &mut spans,
            "see https://example.com/path and done",
            THEME.text,
            None,
            Modifier::empty(),
            0,
            0,
            0,
        );
        assert!(spans.len() >= 3);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "see https://example.com/path and done");
        let link = spans
            .iter()
            .find(|s| s.content.contains("https://example.com/path"))
            .expect("url span");
        assert_eq!(link.style.fg, Some(THEME.link));
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn urls_after_multibyte_bullet_do_not_panic() {
        // Regression: byte-walking sliced inside '•' (3-byte UTF-8).
        let line = "• gitlab_investigate_failed_jobs {\"url\":\"https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/pipelines/19467566\"}";
        let mut spans = Vec::new();
        push_text_with_urls(
            &mut spans,
            line,
            THEME.text,
            None,
            Modifier::empty(),
            0,
            0,
            0,
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, line);
        assert!(spans.iter().any(|s| {
            s.content.contains("https://orahub.oci.oraclecorp.com")
                && s.style.fg == Some(THEME.link)
        }));
    }

    #[test]
    fn parse_line_with_bullet_and_url_does_not_panic() {
        let line = "• gitlab_investigate_failed_jobs {\"url\":\"https://example.com/x\"}";
        let rendered = parse_line_markdown(line, 0, 0, 0, false, false, THEME.text);
        let joined: String = rendered.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("https://example.com/x"));
        assert!(joined.contains('•') || joined.contains("gitlab_investigate"));
    }

    #[test]
    fn short_tool_args_hint_extracts_path_not_json_blob() {
        let args = r#"{"path":"hack/test-e2e-focused-snapshot-scope.sh","offset":1}"#;
        assert_eq!(
            short_tool_args_hint("read_file", args),
            "hack/test-e2e-focused-snapshot-scope.sh"
        );
        let grep = r#"{"pattern":"operator_setup_watch_namespace_csv","path":"."}"#;
        assert_eq!(
            short_tool_args_hint("grep", grep),
            "operator_setup_watch_namespace_csv"
        );
    }

    #[test]
    fn take_next_user_prompt_skips_slash_commands() {
        let mut q = VecDeque::from([
            "/model".to_string(),
            "fix the bug".to_string(),
            "/help".to_string(),
        ]);
        assert_eq!(take_next_user_prompt(&mut q).as_deref(), Some("fix the bug"));
        assert!(take_next_user_prompt(&mut q).is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn fold_expanded_tool_detail_does_not_panic_on_render() {
        let session = Session::new(std::path::PathBuf::from("/tmp"), "xai.grok-4.7".into());
        let mut app = TuiApp::new(&session, vec!["xai.grok-4.7".into()]);
        let header = "▸ ✔ read_file · 3 lines";
        app.output_text.push_str(header);
        app.output_text.push('\n');
        let body_start = app.output_text.len();
        app.output_text.push_str("assistant follow-up\n");
        app.tool_cards.push(ToolCard {
            header_start: 0,
            header_end: header.len(),
            body_start,
            body_end: body_start,
            summary: "3 lines".into(),
            detail: "  1|alpha\n  2|beta\n  3|gamma\n".into(),
            collapsed: false, // expanded injects detail into folded view
            is_error: false,
            completed: true,
            hidden: false,
        });
        // Must not panic at output_text[os..oe].
        let lines = app.get_styled_output_lines();
        assert!(lines.len() >= 2);
        app.tool_cards[0].collapsed = true;
        let folded_lines = app.get_styled_output_lines();
        assert!(folded_lines.len() >= 2);
    }

    #[test]
    fn prune_tool_status_window_keeps_only_last_few_lines() {
        let session = Session::new(std::path::PathBuf::from("/tmp"), "xai.grok-4.7".into());
        let mut app = TuiApp::new(&session, vec!["xai.grok-4.7".into()]);
        app.output_text.clear();
        for i in 0..5 {
            let header = format!("✔ shell · exit 0 · {i}");
            let hs = app.output_text.len();
            app.output_text.push_str(&header);
            app.output_text.push('\n');
            let he = hs + header.len();
            app.tool_cards.push(ToolCard {
                header_start: hs,
                header_end: he,
                body_start: he + 1,
                body_end: he + 1,
                summary: format!("exit 0 · {i}"),
                detail: String::new(),
                collapsed: true,
                is_error: false,
                completed: true,
                hidden: false,
            });
        }
        app.prune_tool_status_window();
        let visible = app.tool_cards.iter().filter(|c| !c.hidden).count();
        assert_eq!(visible, TOOL_STATUS_VISIBLE_MAX);
        // Oldest successes erased; last three headers remain.
        assert!(app.tool_cards[0].hidden);
        assert!(app.tool_cards[1].hidden);
        assert!(!app.tool_cards[2].hidden);
        assert!(!app.tool_cards[3].hidden);
        assert!(!app.tool_cards[4].hidden);
        assert!(!app.output_text.contains("exit 0 · 0"));
        assert!(app.output_text.contains("exit 0 · 4"));
        let tool_lines = app
            .output_text
            .lines()
            .filter(|l| l.contains('✔') || l.contains('✖'))
            .count();
        assert!(tool_lines <= TOOL_STATUS_VISIBLE_MAX);
    }

    #[test]
    fn fold_collapsed_does_not_inject_expand_hint() {
        let session = Session::new(std::path::PathBuf::from("/tmp"), "xai.grok-4.7".into());
        let mut app = TuiApp::new(&session, vec!["xai.grok-4.7".into()]);
        app.output_text.clear();
        let header = "▸ ✔ grep · 4 matches";
        app.output_text.push_str(header);
        app.output_text.push('\n');
        let body_start = app.output_text.len();
        app.output_text.push_str("assistant text\n");
        app.tool_cards.push(ToolCard {
            header_start: 0,
            header_end: header.len(),
            body_start,
            body_end: body_start,
            summary: "4 matches".into(),
            detail: "  a.rs:1:foo\n  b.rs:2:bar\n".into(),
            collapsed: true,
            is_error: false,
            completed: true,
            hidden: false,
        });
        let (folded, _) = app.fold();
        assert!(folded.contains("▸ ✔ grep · 4 matches"));
        assert!(folded.contains("assistant text"));
        assert!(
            !folded.contains("click header"),
            "collapsed cards must not inject expand hints: {folded}"
        );
        assert!(
            !folded.contains("a.rs:1:foo"),
            "collapsed detail must stay off the transcript"
        );
    }

    #[test]
    fn options_inline_height_leaves_transcript_room() {
        let h = options_inline_height(40, 4);
        assert!(h >= 4, "height={h}");
        assert!(h <= 37, "must leave ≥3 rows for transcript, got {h}");
        // Tiny frame: still returns something usable.
        let tiny = options_inline_height(5, 8);
        assert!(tiny >= 1);
        assert!(tiny <= 5);
    }

    #[test]
    fn custom_answer_cursor_edits_in_place() {
        let mut o = OptionsState {
            prompt: "pick".into(),
            options: vec!["A".into(), "B".into()],
            selected: 2,
            custom: "hello".into(),
            custom_cursor: 5,
        };
        o.move_custom_cursor(-2);
        assert_eq!(o.custom_cursor, 3);
        o.insert_custom_char('X');
        assert_eq!(o.custom, "helXlo");
        assert_eq!(o.custom_cursor, 4);
        o.backspace_custom();
        assert_eq!(o.custom, "hello");
        assert!(o.custom_line_count(10) >= 1);
        assert_eq!(o.text(), "hello");
    }

    #[test]
    fn prune_prefers_keeping_error_cards() {
        let session = Session::new(std::path::PathBuf::from("/tmp"), "xai.grok-4.7".into());
        let mut app = TuiApp::new(&session, vec!["xai.grok-4.7".into()]);
        app.output_text.clear();
        let specs = [
            ("✖ shell · exit 128", true),
            ("✔ shell · exit 0 · a", false),
            ("✔ shell · exit 0 · b", false),
            ("✔ shell · exit 0 · c", false),
            ("✔ shell · exit 0 · d", false),
        ];
        for (header, is_error) in specs {
            let hs = app.output_text.len();
            app.output_text.push_str(header);
            app.output_text.push('\n');
            let he = hs + header.len();
            app.tool_cards.push(ToolCard {
                header_start: hs,
                header_end: he,
                body_start: he + 1,
                body_end: he + 1,
                summary: header.into(),
                detail: String::new(),
                collapsed: true,
                is_error,
                completed: true,
                hidden: false,
            });
        }
        app.prune_tool_status_window();
        assert!(!app.tool_cards[0].hidden, "error card should stay");
        assert!(app.output_text.contains("exit 128"));
        let visible = app.tool_cards.iter().filter(|c| !c.hidden).count();
        assert_eq!(visible, TOOL_STATUS_VISIBLE_MAX);
    }
}
