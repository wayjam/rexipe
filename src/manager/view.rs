use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Semantic color tones mapped independently by ratatui (with color-profile fallback)
/// and by the Rex 1.1 Lua Block renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    #[default]
    Default,
    Accent,
    Muted,
    Ok,
    Warn,
    Danger,
    Strong,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledSpan {
    pub text: String,
    #[serde(default, skip_serializing_if = "is_default_tone")]
    pub tone: Tone,
}

fn is_default_tone(t: &Tone) -> bool {
    *t == Tone::Default
}

impl StyledSpan {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tone: Tone::Default,
        }
    }

    pub fn styled(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyHint {
    pub key: String,
    pub label: String,
}

impl KeyHint {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitFocus {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableRow {
    pub id: String,
    pub selected: bool,
    pub marked: bool,
    pub cells: Vec<StyledSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyState {
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvItem {
    pub key: String,
    pub value: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub spans: Vec<StyledSpan>,
}

pub fn wrap_spans(spans: &[StyledSpan], width: usize) -> Vec<LogLine> {
    let mut rows = Vec::new();
    let mut row = Vec::<StyledSpan>::new();
    let mut cells = 0;
    for span in spans {
        for grapheme in span.text.graphemes(true) {
            let n = display_width(grapheme);
            if cells > 0 && cells + n > width {
                rows.push(LogLine {
                    spans: std::mem::take(&mut row),
                });
                cells = 0;
            }
            if let Some(last) = row.last_mut().filter(|last| last.tone == span.tone) {
                last.text.push_str(grapheme);
            } else {
                row.push(StyledSpan::styled(grapheme, span.tone));
            }
            cells += n;
        }
    }
    rows.push(LogLine { spans: row });
    rows
}

/// 7-node semantic ViewTree (SDUI v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Node {
    Page {
        title: String,
        status: String,
        status_tone: Tone,
        readonly_badge: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_bar: Option<String>,
        body: Box<Node>,
        footer: String,
        hints: Vec<KeyHint>,
    },
    Split {
        left_width: u16,
        focus: SplitFocus,
        left: Box<Node>,
        right: Box<Node>,
    },
    Table {
        summary: String,
        headers: String,
        rows: Vec<TableRow>,
        empty: Option<EmptyState>,
    },
    KvList {
        title: String,
        scroll: usize,
        total_rows: usize,
        lines: Vec<LogLine>,
    },
    LogView {
        title: String,
        follow: bool,
        lines: Vec<LogLine>,
        position: usize,
        paused_new: usize,
        dropped: usize,
    },
    Prompt {
        title: String,
        label: String,
        value: String,
        placeholder: String,
        help: String,
    },
    Confirm {
        title: String,
        lines: Vec<String>,
    },
}

pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut escaped = String::with_capacity(line.len());
        for ch in line.chars() {
            if ch.is_control() {
                escaped.extend(ch.escape_debug());
            } else {
                escaped.push(ch);
            }
        }
        let mut row = String::new();
        let mut cells = 0;
        for grapheme in escaped.graphemes(true) {
            let n = display_width(grapheme);
            if cells > 0 && cells + n > width {
                rows.push(std::mem::take(&mut row));
                cells = 0;
            }
            row.push_str(grapheme);
            cells += n;
        }
        rows.push(row);
    }
    rows
}

/// Display width of a string in terminal cells using `unicode-width`.
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncate a string to fit within `max_width` terminal cells, appending `…` if truncated.
pub fn truncate_cells(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let limit = max_width - 1;
    let mut out = String::new();
    let mut width = 0;
    for cluster in s.graphemes(true) {
        let cw = display_width(cluster);
        if width + cw > limit {
            break;
        }
        out.push_str(cluster);
        width += cw;
    }
    out.push('…');
    out
}

/// Pad or truncate a string to an exact terminal cell width (left-aligned).
pub fn pad_cells(s: &str, width: usize) -> String {
    let mut out = truncate_cells(s, width);
    let current = display_width(&out);
    if current < width {
        out.extend(std::iter::repeat_n(' ', width - current));
    }
    out
}

/// Parse ANSI SGR escape sequences into structured `StyledSpan`s mapped to semantic `Tone`s.
/// Strips non-SGR CSI/OSC sequences and control bytes so raw escape sequences never leak to UIs.
pub fn parse_ansi_spans(input: &str, base_tone: Tone) -> Vec<StyledSpan> {
    let mut spans: Vec<StyledSpan> = Vec::new();
    let mut buf = String::new();
    let mut tone = base_tone;
    let bytes = input.as_bytes();
    let mut i = 0;

    let flush = |buf: &mut String, tone: Tone, spans: &mut Vec<StyledSpan>| {
        if !buf.is_empty() {
            if let Some(last) = spans.last_mut() {
                if last.tone == tone {
                    last.text.push_str(buf);
                    buf.clear();
                    return;
                }
            }
            spans.push(StyledSpan::styled(std::mem::take(buf), tone));
        }
    };

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            flush(&mut buf, tone, &mut spans);
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: ESC [ params final_byte (0x40..=0x7e)
                    i += 1;
                    let start = i;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        let final_byte = bytes[i];
                        let params = &input[start..i];
                        i += 1;
                        if final_byte == b'm' {
                            tone = apply_sgr_params(params, tone, base_tone);
                        }
                    }
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    let osc = bytes[i] == b']';
                    i += 1;
                    while i < bytes.len() {
                        if osc && bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    i += input[i..].chars().next().map_or(0, char::len_utf8);
                }
            }
            continue;
        }

        // Decode UTF-8 char from current byte index
        let rest = &input[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '\t' {
            buf.push_str("    ");
        } else if !ch.is_control() {
            buf.push(ch);
        }
    }
    flush(&mut buf, tone, &mut spans);
    if spans.is_empty() {
        spans.push(StyledSpan::styled(String::new(), base_tone));
    }
    spans
}

fn apply_sgr_params(params: &str, current: Tone, base_tone: Tone) -> Tone {
    if params.is_empty() {
        return base_tone;
    }
    let mut tone = current;
    let mut parts = params.split(';');
    while let Some(part) = parts.next() {
        let code = part.parse::<u16>().unwrap_or(0);
        match code {
            0 => tone = base_tone,
            1 => {
                if tone == Tone::Default || tone == Tone::Muted {
                    tone = Tone::Strong;
                }
            }
            2 => tone = Tone::Muted,
            22 => {
                if tone == Tone::Strong || tone == Tone::Muted {
                    tone = base_tone;
                }
            }
            31 | 91 => tone = Tone::Danger,
            32 | 92 => tone = Tone::Ok,
            33 | 93 => tone = Tone::Warn,
            34 | 35 | 36 | 94 | 95 | 96 => tone = Tone::Accent,
            30 | 90 => tone = Tone::Muted,
            37 | 97 => tone = Tone::Strong,
            39 => tone = base_tone,
            38 => {
                // Extended 256-color or truecolor fg: skip extra parameters safely
                if let Some(mode) = parts.next() {
                    if mode == "5" {
                        let _ = parts.next();
                    } else if mode == "2" {
                        let _ = parts.next();
                        let _ = parts.next();
                        let _ = parts.next();
                    }
                }
            }
            48 => {
                if let Some(mode) = parts.next() {
                    if mode == "5" {
                        let _ = parts.next();
                    } else if mode == "2" {
                        let _ = parts.next();
                        let _ = parts.next();
                        let _ = parts.next();
                    }
                }
            }
            _ => {}
        }
    }
    tone
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_spans_map_sgr_and_strip_escapes() {
        let spans = parse_ansi_spans("\x1b[32mok\x1b[0m \x1b[1;31merr\x1b[0m", Tone::Default);
        assert_eq!(
            spans,
            vec![
                StyledSpan::styled("ok", Tone::Ok),
                StyledSpan::styled(" ", Tone::Default),
                StyledSpan::styled("err", Tone::Danger),
            ]
        );
    }

    #[test]
    fn unicode_truncate_and_pad_respects_wide_chars() {
        assert_eq!(display_width("中文ab"), 6);
        assert_eq!(truncate_cells("中文测试", 5), "中文…");
        assert_eq!(display_width(&pad_cells("中文", 6)), 6);
    }
}
