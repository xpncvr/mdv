use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{self, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant, SystemTime},
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crossterm::{
    cursor,
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers,
        MouseEventKind,
    },
    execute, queue,
    style::{self, Attribute, Color, Stylize},
    terminal::{self, ClearType},
};

use pulldown_cmark::{Alignment, CodeBlockKind, Event as MdEvent, Options, Parser, Tag, TagEnd};
use walkdir::WalkDir;

// ── colours ───────────────────────────────────────────────────────────────────

const ACCENT: Color = Color::Rgb { r: 80, g: 160, b: 255 };
const DIM: Color = Color::Rgb { r: 100, g: 100, b: 110 };
const SUBTITLE: Color = Color::Rgb { r: 130, g: 130, b: 140 };
const HEADING_COLOR: Color = Color::Rgb { r: 130, g: 200, b: 255 };
const CODE_FG: Color = Color::Rgb { r: 220, g: 180, b: 100 };
const CODE_BG: Color = Color::Rgb { r: 35, g: 35, b: 40 };
const LINK_COLOR: Color = Color::Rgb { r: 100, g: 180, b: 255 };
const LINK_SEL_BG: Color = Color::Rgb { r: 30, g: 55, b: 90 };
const STRIKE_COLOR: Color = Color::Rgb { r: 120, g: 120, b: 130 };
const CHECK_DONE: Color = Color::Rgb { r: 100, g: 220, b: 120 };
const CHECK_TODO: Color = Color::Rgb { r: 160, g: 160, b: 170 };
const TABLE_BORDER: Color = Color::Rgb { r: 80, g: 80, b: 100 };
const SEARCH_HL_FG: Color = Color::Black;
const SEARCH_HL_BG: Color = Color::Rgb { r: 255, g: 200, b: 0 };
const SEARCH_CUR_BG: Color = Color::Rgb { r: 255, g: 120, b: 0 };

// ── CLI args ──────────────────────────────────────────────────────────────────

struct Args {
    file: Option<String>,
    width: Option<usize>,
    show_hidden: bool,
}

fn print_help() {
    println!("\
mdv — terminal markdown viewer

USAGE:
    mdv [OPTIONS] [FILE]

ARGS:
    [FILE]    Markdown file to render ('-' reads from stdin).
              Omit to open the interactive file browser.

OPTIONS:
    -h, --help           Show this help message
    -V, --version        Show version
    -w, --width <N>      Word-wrap column (default: terminal width − 4)
    -a, --all            Show hidden files in the browser

BROWSER KEYS:
    j / k / ↑ / ↓       Navigate
    h / ←                Collapse folder
    l / → / Enter        Expand folder / open file
    J / K                Jump 5
    /                    Search all files
    b                    Toggle hidden files
    r                    Refresh file list
    ?                    Show all key bindings
    q / Ctrl-C           Quit

PAGER KEYS:
    j / k / ↑ / ↓       Scroll
    J / K                Jump 5 lines
    Ctrl-d / Ctrl-u      Half page down / up
    g / G                Top / bottom
    Tab / Shift-Tab      Next / prev link
    Enter                Open selected link in browser
    y                    Copy selected link URL to clipboard
    /                    Search in document
    n / N                Next / prev match
    Esc / q              Back to browser");
}

fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut args = Args { file: None, width: None, show_hidden: false };
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "-h" | "--help" => { print_help(); std::process::exit(0); }
            "-V" | "--version" => {
                println!("mdv {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-a" | "--all" => { args.show_hidden = true; }
            "-w" | "--width" => {
                i += 1;
                if let Some(v) = raw.get(i) {
                    args.width = v.parse().ok();
                } else {
                    eprintln!("--width requires a value"); std::process::exit(1);
                }
            }
            s if s.starts_with("--width=") => {
                args.width = s["--width=".len()..].parse().ok();
            }
            s if !s.starts_with('-') || s == "-" => {
                args.file = Some(s.to_string());
            }
            s => {
                eprintln!("Unknown option: {s}\nRun with --help for usage.");
                std::process::exit(1);
            }
        }
        i += 1;
    }
    args
}

// ── styled line ───────────────────────────────────────────────────────────────
//
// Each segment is (text, style, link_url).  link_url is Some(...) for text
// that belongs to a markdown link, carrying the destination URL.  This lets
// the pager build a navigable link index without a separate pass.

type Seg = (String, style::ContentStyle, Option<String>);

#[derive(Clone)]
struct StyledLine {
    segments: Vec<Seg>,
}

impl StyledLine {
    fn plain(s: impl Into<String>) -> Self {
        Self { segments: vec![(s.into(), style::ContentStyle::default(), None)] }
    }

    fn plain_text(&self) -> String {
        self.segments.iter().map(|(t, _, _)| t.as_str()).collect()
    }

    /// Append the plain text into a reusable buffer, avoiding a fresh
    /// allocation per call.
    fn write_plain_into(&self, buf: &mut String) {
        buf.clear();
        for (t, _, _) in &self.segments {
            buf.push_str(t);
        }
    }
}

// ── search highlight ──────────────────────────────────────────────────────────

fn highlight_matches(line: &StyledLine, query: &str, is_current: bool) -> StyledLine {
    if query.is_empty() { return line.clone(); }

    let text: String = line.plain_text();
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    let qchars: Vec<char> = query.to_lowercase().chars().collect();
    let qlen = qchars.len();
    if qlen == 0 { return line.clone(); }

    let nchars = text.chars().count();
    let mut hl = vec![false; nchars];
    for i in 0..lower.len() {
        if i + qlen <= lower.len() && lower[i..i + qlen] == qchars[..] {
            for j in i..i + qlen {
                if j < nchars { hl[j] = true; }
            }
        }
    }

    let hl_style = {
        let mut s = style::ContentStyle::new();
        s.foreground_color = Some(SEARCH_HL_FG);
        s.background_color = Some(if is_current { SEARCH_CUR_BG } else { SEARCH_HL_BG });
        s.attributes.set(Attribute::Bold);
        s
    };

    let mut segments: Vec<Seg> = Vec::new();
    let mut pos = 0usize;
    for (seg_text, cs, link) in &line.segments {
        let mut buf = String::new();
        let mut buf_hl = false;
        let mut started = false;
        for ch in seg_text.chars() {
            let is_hl = hl.get(pos).copied().unwrap_or(false);
            pos += 1;
            if started && is_hl != buf_hl {
                let t = std::mem::take(&mut buf);
                if buf_hl { segments.push((t, hl_style, None)); }
                else { segments.push((t, *cs, link.clone())); }
            }
            buf.push(ch);
            buf_hl = is_hl;
            started = true;
        }
        if started {
            if buf_hl { segments.push((buf, hl_style, None)); }
            else { segments.push((buf, *cs, link.clone())); }
        }
    }

    StyledLine { segments }
}

// ── code syntax highlight ─────────────────────────────────────────────────────

fn highlight_code_line(line: &str, lang: &str) -> Vec<(String, style::ContentStyle)> {
    let keywords: &[&str] = match lang {
        "rust" | "rs" => &[
            "fn", "let", "mut", "pub", "use", "mod", "struct", "enum", "impl", "trait",
            "where", "for", "in", "if", "else", "match", "return", "self", "Self",
            "true", "false", "const", "static", "type", "async", "await", "move",
            "ref", "loop", "while", "break", "continue", "unsafe", "extern", "crate",
            "super", "dyn", "Box", "Option", "Result", "Some", "None", "Ok", "Err",
            "Vec", "String", "str", "i32", "u32", "i64", "u64", "usize", "bool",
        ],
        "python" | "py" => &[
            "def", "class", "import", "from", "as", "return", "if", "elif", "else",
            "for", "while", "in", "not", "and", "or", "is", "None", "True", "False",
            "with", "yield", "lambda", "pass", "break", "continue", "try", "except",
            "finally", "raise", "del", "global", "nonlocal", "assert", "print",
            "self", "super", "int", "str", "list", "dict", "set", "tuple", "bool",
        ],
        "javascript" | "js" | "typescript" | "ts" => &[
            "const", "let", "var", "function", "return", "if", "else", "for", "while",
            "class", "extends", "new", "this", "typeof", "instanceof", "import",
            "export", "default", "from", "async", "await", "true", "false", "null",
            "undefined", "void", "in", "of", "try", "catch", "finally", "throw",
            "switch", "case", "break", "continue", "delete", "type", "interface",
            "enum", "readonly", "public", "private", "protected", "static",
        ],
        "go" => &[
            "func", "var", "const", "type", "struct", "interface", "map", "chan",
            "package", "import", "return", "if", "else", "for", "range", "switch",
            "case", "default", "select", "go", "defer", "make", "new", "nil",
            "true", "false", "error", "string", "int", "int64", "bool", "byte",
        ],
        _ => &[],
    };

    let kw_color = Color::Rgb { r: 210, g: 120, b: 220 };
    let str_color = Color::Rgb { r: 150, g: 210, b: 120 };
    let num_color = Color::Rgb { r: 200, g: 160, b: 80 };
    let cmt_color = Color::Rgb { r: 100, g: 120, b: 100 };
    let default_cs = {
        let mut s = style::ContentStyle::new();
        s.foreground_color = Some(CODE_FG);
        s.background_color = Some(CODE_BG);
        s
    };

    if keywords.is_empty() { return vec![(line.to_string(), default_cs)]; }

    macro_rules! cs {
        ($fg:expr) => {{
            let mut s = style::ContentStyle::new();
            s.foreground_color = Some($fg);
            s.background_color = Some(CODE_BG);
            s
        }};
    }

    // Scan over bytes (with UTF-8-safe boundaries) instead of allocating a
    // Vec<char> per line. All the syntactically significant characters are
    // ASCII; multibyte UTF-8 bytes (>= 0x80) are only ever folded into words.
    let is_js = matches!(lang, "javascript" | "js" | "typescript" | "ts");
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out: Vec<(String, style::ContentStyle)> = Vec::new();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if (b == b'/' && i + 1 < len && bytes[i + 1] == b'/') || (b == b'#' && !is_js) {
            out.push((line[i..].to_string(), cs!(cmt_color)));
            break;
        }
        if b == b'"' || b == b'\'' {
            let q = b;
            let mut j = i + 1;
            while j < len {
                if bytes[j] == b'\\' { j += 1; } else if bytes[j] == q { j += 1; break; }
                j += 1;
            }
            let j = j.min(len);
            out.push((line[i..j].to_string(), cs!(str_color)));
            i = j;
            continue;
        }
        if b.is_ascii_digit() {
            let mut j = i;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'.') { j += 1; }
            out.push((line[i..j].to_string(), cs!(num_color)));
            i = j;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            let mut j = i;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] >= 0x80) { j += 1; }
            let word = &line[i..j];
            out.push((word.to_string(), if keywords.contains(&word) { cs!(kw_color) } else { default_cs }));
            i = j;
            continue;
        }
        out.push((line[i..i + 1].to_string(), default_cs));
        i += 1;
    }
    out
}

// ── table rendering ───────────────────────────────────────────────────────────

struct TableBuf {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: String,
    head_done: bool,
}

impl TableBuf {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: String::new(),
            head_done: false,
        }
    }

    fn emit(self) -> Vec<StyledLine> {
        let ncols = self.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if ncols == 0 { return Vec::new(); }

        let mut widths = vec![1usize; ncols];
        for row in &self.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }

        let border_cs = { let mut s = style::ContentStyle::new(); s.foreground_color = Some(TABLE_BORDER); s };
        let header_cs = { let mut s = style::ContentStyle::new(); s.foreground_color = Some(Color::White); s.attributes.set(Attribute::Bold); s };
        let cell_cs = style::ContentStyle::default();

        let make_border = |left: &str, mid: &str, right: &str, fill: &str| -> StyledLine {
            let mut seg = String::new();
            seg.push_str(left);
            for (i, &w) in widths.iter().enumerate() {
                seg.push_str(&fill.repeat(w + 2));
                if i + 1 < ncols { seg.push_str(mid); }
            }
            seg.push_str(right);
            StyledLine { segments: vec![(seg, border_cs, None)] }
        };

        let make_row = |row: &Vec<String>, is_header: bool| -> StyledLine {
            let cs = if is_header { header_cs } else { cell_cs };
            let mut segs: Vec<Seg> = Vec::new();
            segs.push(("│".to_string(), border_cs, None));
            for (i, &w) in widths.iter().enumerate() {
                let cell = row.get(i).map(|s| s.as_str()).unwrap_or("");
                let clen = cell.chars().count();
                let align = self.alignments.get(i).copied().unwrap_or(Alignment::Left);
                let padded = match align {
                    Alignment::Right => format!(" {:>width$} ", cell, width = w),
                    Alignment::Center => {
                        let total = w;
                        let left = (total.saturating_sub(clen)) / 2;
                        let right = total.saturating_sub(clen) - left;
                        format!(" {}{}{} ", " ".repeat(left), cell, " ".repeat(right))
                    }
                    _ => format!(" {:<width$} ", cell, width = w),
                };
                segs.push((padded, cs, None));
                segs.push(("│".to_string(), border_cs, None));
            }
            StyledLine { segments: segs }
        };

        let mut out: Vec<StyledLine> = Vec::new();
        out.push(StyledLine::plain(""));
        out.push(make_border("┌", "┬", "┐", "─"));

        for (i, row) in self.rows.iter().enumerate() {
            out.push(make_row(row, i == 0));
            if i == 0 {
                out.push(make_border("├", "┼", "┤", "─"));
            } else if i + 1 < self.rows.len() {
                out.push(make_border("├", "┼", "┤", "─"));
            }
        }

        out.push(make_border("└", "┴", "┘", "─"));
        out.push(StyledLine::plain(""));
        out
    }
}

// ── markdown renderer ─────────────────────────────────────────────────────────

fn render_markdown(src: &str) -> Vec<StyledLine> {
    let mut lines: Vec<StyledLine> = Vec::new();
    let mut current: Vec<Seg> = Vec::new();
    let mut style_stack: Vec<style::ContentStyle> = vec![style::ContentStyle::default()];
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut heading_level: u32 = 0;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut link_url_stack: Vec<String> = Vec::new();
    let mut table: Option<TableBuf> = None;

    macro_rules! top {
        () => { style_stack.last().cloned().unwrap_or_default() };
    }
    macro_rules! flush {
        () => {{
            let segs = std::mem::take(&mut current);
            if !segs.is_empty() {
                lines.push(StyledLine { segments: segs });
            }
        }};
    }

    let opts = Options::all();
    let parser = Parser::new_ext(src, opts);

    for ev in parser {
        if let Some(ref mut tb) = table {
            match &ev {
                MdEvent::Text(t) => { tb.current_cell.push_str(t); continue; }
                MdEvent::Code(t) => { tb.current_cell.push_str(t); continue; }
                MdEvent::SoftBreak | MdEvent::HardBreak => { tb.current_cell.push(' '); continue; }
                MdEvent::Start(Tag::TableCell) => { tb.current_cell.clear(); continue; }
                MdEvent::End(TagEnd::TableCell) => {
                    let cell = std::mem::take(&mut tb.current_cell);
                    tb.current_row.push(cell);
                    continue;
                }
                MdEvent::Start(Tag::TableRow) | MdEvent::Start(Tag::TableHead) => { tb.current_row.clear(); continue; }
                MdEvent::End(TagEnd::TableHead) => {
                    let row = std::mem::take(&mut tb.current_row);
                    tb.rows.push(row);
                    tb.head_done = true;
                    continue;
                }
                MdEvent::End(TagEnd::TableRow) => {
                    let row = std::mem::take(&mut tb.current_row);
                    tb.rows.push(row);
                    continue;
                }
                MdEvent::End(TagEnd::Table) => {
                    let tb = table.take().unwrap();
                    lines.extend(tb.emit());
                    continue;
                }
                MdEvent::Start(Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. }) => continue,
                MdEvent::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link) => continue,
                _ => {}
            }
        }

        match ev {
            MdEvent::Start(tag) => match tag {
                Tag::Table(aligns) => {
                    flush!();
                    table = Some(TableBuf::new(aligns.to_vec()));
                }
                Tag::Heading { level, .. } => {
                    heading_level = level as u32;
                    let mut s = style::ContentStyle::new();
                    s.foreground_color = Some(HEADING_COLOR);
                    s.attributes.set(Attribute::Bold);
                    style_stack.push(s);
                }
                Tag::Strong => { let mut s = top!(); s.attributes.set(Attribute::Bold); style_stack.push(s); }
                Tag::Emphasis => { let mut s = top!(); s.attributes.set(Attribute::Italic); style_stack.push(s); }
                Tag::Strikethrough => {
                    let mut s = top!();
                    s.foreground_color = Some(STRIKE_COLOR);
                    s.attributes.set(Attribute::CrossedOut);
                    style_stack.push(s);
                }
                Tag::Link { dest_url, .. } => {
                    link_url_stack.push(dest_url.to_string());
                    let mut s = top!();
                    s.foreground_color = Some(LINK_COLOR);
                    s.attributes.set(Attribute::Underlined);
                    style_stack.push(s);
                }
                Tag::CodeBlock(kind) => {
                    in_code_block = true;
                    code_lang = match kind {
                        CodeBlockKind::Fenced(l) => l.to_string().to_lowercase(),
                        _ => String::new(),
                    };
                    flush!();
                }
                Tag::List(start) => { list_stack.push(start); }
                Tag::Item => {
                    flush!();
                    let depth = list_stack.len().saturating_sub(1);
                    let indent = "  ".repeat(depth);
                    let bullet = match list_stack.last_mut() {
                        Some(Some(n)) => { let s = format!("{}{}. ", indent, n); *n += 1; s }
                        _ => format!("{}{}", indent, match depth % 3 { 0 => "• ", 1 => "◦ ", _ => "▪ " }),
                    };
                    current.push((bullet, top!(), None));
                }
                Tag::BlockQuote(_) => {
                    let mut s = top!();
                    s.foreground_color = Some(DIM);
                    style_stack.push(s);
                    current.push(("│ ".to_string(), s, None));
                }
                _ => {}
            },

            MdEvent::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    flush!();
                    lines.push(StyledLine::plain(""));
                    style_stack.pop();
                    heading_level = 0;
                }
                TagEnd::Paragraph => { flush!(); lines.push(StyledLine::plain("")); }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() { lines.push(StyledLine::plain("")); }
                }
                TagEnd::Item => { flush!(); }
                TagEnd::BlockQuote => { flush!(); style_stack.pop(); }
                TagEnd::CodeBlock => { in_code_block = false; code_lang.clear(); lines.push(StyledLine::plain("")); }
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => { style_stack.pop(); }
                TagEnd::Link => {
                    style_stack.pop();
                    link_url_stack.pop();
                }
                _ => {}
            },

            MdEvent::Text(t) => {
                if in_code_block {
                    let spacer = { let mut s = style::ContentStyle::new(); s.background_color = Some(CODE_BG); s };
                    for line in t.lines() {
                        let mut full: Vec<Seg> = vec![("  ".to_string(), spacer, None)];
                        full.extend(highlight_code_line(line, &code_lang).into_iter().map(|(t, cs)| (t, cs, None)));
                        lines.push(StyledLine { segments: full });
                    }
                } else {
                    let prefix = if heading_level > 0 { "#".repeat(heading_level as usize) + " " } else { String::new() };
                    let link = link_url_stack.last().cloned();
                    current.push((format!("{}{}", prefix, t), top!(), link));
                }
            }

            MdEvent::Code(t) => {
                let mut s = style::ContentStyle::new();
                s.foreground_color = Some(CODE_FG);
                s.background_color = Some(CODE_BG);
                current.push((format!(" {} ", t), s, None));
            }

            MdEvent::TaskListMarker(checked) => {
                if let Some(last) = current.last_mut() {
                    let depth = list_stack.len().saturating_sub(1);
                    let indent = "  ".repeat(depth);
                    let mut s = style::ContentStyle::new();
                    s.attributes.set(Attribute::Bold);
                    if checked {
                        s.foreground_color = Some(CHECK_DONE);
                        *last = (format!("{}☑ ", indent), s, None);
                    } else {
                        s.foreground_color = Some(CHECK_TODO);
                        *last = (format!("{}☐ ", indent), s, None);
                    }
                }
            }

            MdEvent::SoftBreak | MdEvent::HardBreak => { flush!(); }

            MdEvent::Rule => {
                flush!();
                lines.push(StyledLine::plain("────────────────────────────────────────"));
                lines.push(StyledLine::plain(""));
            }

            _ => {}
        }
    }

    if !current.is_empty() {
        lines.push(StyledLine { segments: current });
    }
    lines
}

// ── word wrap ─────────────────────────────────────────────────────────────────

fn wrap_lines(lines: Vec<StyledLine>, width: usize) -> Vec<StyledLine> {
    if width == 0 { return lines; }
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let total: usize = line.segments.iter().map(|(t, _, _)| t.chars().count()).sum();
        if total <= width { out.push(line); continue; }

        let indent: String = line.segments.first()
            .map(|(t, _, _)| t.chars().take_while(|c| c.is_whitespace()).collect())
            .unwrap_or_default();
        let indent_len = indent.chars().count();

        let mut cur_line: Vec<Seg> = Vec::new();
        let mut cur_len = 0usize;

        for (text, cs, link) in &line.segments {
            let chars: Vec<char> = text.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let start = i;
                while i < chars.len() && chars[i] != ' ' { i += 1; }
                while i < chars.len() && chars[i] == ' ' { i += 1; }
                let token: String = chars[start..i].iter().collect();
                let token_len = token.chars().count();

                if cur_len + token_len > width && cur_len > indent_len {
                    out.push(StyledLine { segments: std::mem::take(&mut cur_line) });
                    if indent_len > 0 {
                        cur_line.push((indent.clone(), *cs, None));
                        cur_len = indent_len;
                    } else {
                        cur_len = 0;
                    }
                }
                cur_len += token_len;
                cur_line.push((token, *cs, link.clone()));
            }
        }
        if !cur_line.is_empty() { out.push(StyledLine { segments: cur_line }); }
    }
    out
}

// ── link utilities ────────────────────────────────────────────────────────────

fn build_section_index(lines: &[StyledLine]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for (i, line) in lines.iter().enumerate() {
        line.write_plain_into(&mut buf);
        let hashes = buf.bytes().take_while(|&c| c == b'#').count();
        if hashes > 0 && buf.as_bytes().get(hashes) == Some(&b' ') {
            out.push((i, buf.trim_end().to_string()));
        }
    }
    out
}

fn build_link_index(lines: &[StyledLine]) -> Vec<(usize, String)> {
    let mut links: Vec<(usize, String)> = Vec::new();
    for (line_idx, line) in lines.iter().enumerate() {
        for (_, _, link) in &line.segments {
            if let Some(url) = link {
                // one entry per (line, url) pair; skip consecutive duplicates
                if links.last() != Some(&(line_idx, url.clone())) {
                    links.push((line_idx, url.clone()));
                }
            }
        }
    }
    links
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn open_url(url: &str) {
    if !is_web_url(url) { return; }
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = url;
}

fn copy_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy",  &[]),
        ("xclip",    &["-selection", "clipboard"]),
        ("xsel",     &["--clipboard", "--input"]),
        ("pbcopy",   &[]),
    ];
    for (cmd, extra_args) in candidates {
        if let Ok(mut child) = Command::new(cmd).args(*extra_args).stdin(Stdio::piped()).spawn() {
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return true;
        }
    }
    false
}

// ── file discovery ────────────────────────────────────────────────────────────

struct FileEntry {
    path: PathBuf,
    modified: SystemTime,
    size: u64,
    display_name: String,
    // "  <age> · <size>" — precomputed at discovery time so the hot draw
    // loop doesn't re-format it on every frame.
    meta: String,
}

impl FileEntry {
    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn age_string(&self) -> String {
        let elapsed = self.modified.elapsed().unwrap_or(Duration::ZERO);
        let secs = elapsed.as_secs();
        if secs < 60 { "now".to_string() }
        else if secs < 3600 { let m = secs / 60; format!("{} minute{} ago", m, if m == 1 { "" } else { "s" }) }
        else if secs < 86400 { let h = secs / 3600; format!("{} hour{} ago", h, if h == 1 { "" } else { "s" }) }
        else { let d = secs / 86400; format!("{} day{} ago", d, if d == 1 { "" } else { "s" }) }
    }

    fn size_string(&self) -> String {
        match self.size {
            b if b < 1_024 => format!("{} B", b),
            b if b < 1_024 * 1_024 => format!("{:.0} KB", b as f64 / 1_024.0),
            b if b < 1_024 * 1_024 * 1_024 => format!("{:.1} MB", b as f64 / (1_024.0 * 1_024.0)),
            b => format!("{:.1} GB", b as f64 / (1_024.0 * 1_024.0 * 1_024.0)),
        }
    }
}

// ── file tree ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
enum VisibleItem {
    Dir { path: PathBuf, depth: usize, expanded: bool },
    File { file_idx: usize, depth: usize },
}

struct FileTree {
    subdirs: std::collections::BTreeMap<String, FileTree>,
    files: Vec<usize>,
}

fn build_file_tree(files: &[FileEntry]) -> FileTree {
    let mut root = FileTree { subdirs: std::collections::BTreeMap::new(), files: Vec::new() };
    for (idx, entry) in files.iter().enumerate() {
        let comps: Vec<_> = entry.path.components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect();
        let mut node = &mut root;
        for comp in comps[..comps.len().saturating_sub(1)].iter() {
            let name = comp.as_os_str().to_string_lossy().into_owned();
            node = node.subdirs.entry(name).or_insert_with(|| FileTree {
                subdirs: std::collections::BTreeMap::new(), files: Vec::new(),
            });
        }
        node.files.push(idx);
    }
    root
}

fn flatten_tree(
    tree: &FileTree,
    dir_expanded: &HashMap<PathBuf, bool>,
    base: &PathBuf,
    depth: usize,
    out: &mut Vec<VisibleItem>,
) {
    for (name, subtree) in &tree.subdirs {
        let path = base.join(name);
        let expanded = *dir_expanded.get(&path).unwrap_or(&false);
        out.push(VisibleItem::Dir { path: path.clone(), depth, expanded });
        if expanded {
            flatten_tree(subtree, dir_expanded, &path, depth + 1, out);
        }
    }
    for &file_idx in &tree.files {
        out.push(VisibleItem::File { file_idx, depth });
    }
}

fn non_md_lang(path: &PathBuf) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    Some(match ext.as_str() {
        "md" | "markdown" => return None,
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "sh" | "bash" => "bash",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "html" | "htm" => "html",
        "css" => "css",
        "sql" => "sql",
        _ => "text",
    })
}

fn discover_files(show_hidden: bool) -> Vec<FileEntry> {
    let mut entries: Vec<FileEntry> = WalkDir::new(".")
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy();
            let hidden = e.path().components().any(|c| {
                let s = c.as_os_str().to_string_lossy();
                s.starts_with('.') && s.len() > 1
            });
            (show_hidden || !hidden)
                && e.file_type().is_file()
                && (name.ends_with(".md") || name.ends_with(".markdown"))
        })
        .map(|e| {
            let md = e.metadata().ok();
            let modified = md.as_ref().and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let path = e.path().to_path_buf();
            let display_name = path.to_string_lossy().trim_start_matches("./").to_string();
            let mut entry = FileEntry { path, modified, size, display_name, meta: String::new() };
            entry.meta = format!("  {} · {}", entry.age_string(), entry.size_string());
            entry
        })
        .collect();
    entries.sort_by(|a, b| b.modified.cmp(&a.modified));
    entries
}

// ── app ───────────────────────────────────────────────────────────────────────

enum Mode { List, Search, Pager, Outline, Help }

struct App {
    files: Vec<FileEntry>,
    // Cached directory tree; rebuilt only when `files` changes, not on every
    // navigation keystroke.
    tree: FileTree,
    visible: Vec<VisibleItem>,
    dir_expanded: HashMap<PathBuf, bool>,
    selected: usize,
    list_scroll: usize,
    query: String,
    show_hidden: bool,
    mode: Mode,
    pager_lines: Vec<StyledLine>,
    pager_scroll: usize,
    pager_search: String,
    pager_search_typing: bool,
    pager_matches: Vec<usize>,
    pager_match_idx: usize,
    pager_links: Vec<(usize, String)>,
    pager_link_idx: Option<usize>,
    pager_sections: Vec<(usize, String)>,
    outline_selected: usize,
    pager_title: Option<String>,
    // file watcher for the currently open document
    _watcher: Option<RecommendedWatcher>,
    watch_rx: Option<mpsc::Receiver<()>>,
    watched_path: Option<PathBuf>,
    status_msg: Option<(String, Instant)>,
    size: (u16, u16),
    wrap_width: usize,
}

impl App {
    fn new(show_hidden: bool) -> Self {
        let size = terminal::size().unwrap_or((80, 24));
        let files = discover_files(show_hidden);
        let dir_expanded: HashMap<PathBuf, bool> = HashMap::new();
        let tree = build_file_tree(&files);
        let mut visible = Vec::new();
        flatten_tree(&tree, &dir_expanded, &PathBuf::new(), 0, &mut visible);
        Self {
            files, tree, visible, dir_expanded,
            selected: 0, list_scroll: 0,
            query: String::new(), show_hidden,
            mode: Mode::List,
            pager_lines: Vec::new(), pager_scroll: 0,
            pager_search: String::new(),
            pager_search_typing: false,
            pager_matches: Vec::new(),
            pager_match_idx: 0,
            pager_links: Vec::new(),
            pager_link_idx: None,
            pager_sections: Vec::new(),
            outline_selected: 0,
            pager_title: None,
            _watcher: None,
            watch_rx: None,
            watched_path: None,
            status_msg: None,
            size,
            wrap_width: (size.0 as usize).saturating_sub(4).max(40),
        }
    }

    fn rebuild_visible(&mut self) {
        let q = self.query.to_lowercase();
        if q.is_empty() {
            let mut items = Vec::new();
            flatten_tree(&self.tree, &self.dir_expanded, &PathBuf::new(), 0, &mut items);
            self.visible = items;
        } else {
            self.visible = (0..self.files.len())
                .filter(|&i| self.files[i].display_name().to_lowercase().contains(&q))
                .map(|i| VisibleItem::File { file_idx: i, depth: 0 })
                .collect();
        }
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
    }

    fn reload_files(&mut self) {
        self.files = discover_files(self.show_hidden);
        self.tree = build_file_tree(&self.files);
    }

    fn rebuild_visible_reset(&mut self) {
        self.selected = 0;
        self.list_scroll = 0;
        self.rebuild_visible();
    }

    fn collapse_current(&mut self) {
        let (depth, is_expanded_dir) = match self.visible.get(self.selected) {
            Some(VisibleItem::Dir { depth, expanded, .. }) => (*depth, *expanded),
            Some(VisibleItem::File { depth, .. }) => (*depth, false),
            None => return,
        };

        // If on an expanded dir, collapse it in place.
        if is_expanded_dir {
            if let Some(VisibleItem::Dir { path, .. }) = self.visible.get(self.selected).cloned() {
                self.dir_expanded.insert(path, false);
                self.rebuild_visible();
                return;
            }
        }

        // Otherwise jump to the nearest parent dir and collapse it.
        if depth == 0 { return; }
        let parent_depth = depth - 1;
        if let Some(parent_idx) = self.visible[..self.selected].iter().rposition(|v| {
            matches!(v, VisibleItem::Dir { depth: d, .. } if *d == parent_depth)
        }) {
            if let Some(VisibleItem::Dir { path, .. }) = self.visible.get(parent_idx).cloned() {
                self.dir_expanded.insert(path, false);
                self.selected = parent_idx;
                self.rebuild_visible();
                self.ensure_selected_visible();
            }
        }
    }

    fn toggle_or_open(&mut self) {
        match self.visible.get(self.selected).cloned() {
            Some(VisibleItem::File { file_idx, .. }) => {
                let path = self.files[file_idx].path.clone();
                if let Ok(src) = fs::read_to_string(&path) {
                    let title = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    self.open_src(src, None, title);
                    self.start_watch(path);
                }
            }
            Some(VisibleItem::Dir { path, expanded, .. }) => {
                let saved = self.selected;
                self.dir_expanded.insert(path, !expanded);
                self.rebuild_visible();
                self.selected = saved.min(self.visible.len().saturating_sub(1));
                self.ensure_selected_visible();
            }
            None => {}
        }
    }

    fn title_lines(title: &str) -> [StyledLine; 2] {
        let mut cs = style::ContentStyle::new();
        cs.foreground_color = Some(Color::White);
        cs.background_color = Some(ACCENT);
        cs.attributes.set(Attribute::Bold);
        let label = format!(" {} ", title);
        [StyledLine { segments: vec![(label, cs, None)] }, StyledLine::plain("")]
    }

    fn open_src(&mut self, src: String, extra_lang: Option<&str>, title: Option<String>) {
        self.pager_title = title;
        let rendered_src = match extra_lang {
            Some(lang) => format!("```{}\n{}\n```", lang, src.trim_end()),
            None => src,
        };
        let mut lines = wrap_lines(render_markdown(&rendered_src), self.wrap_width);
        if let Some(t) = &self.pager_title {
            let header = Self::title_lines(t);
            lines.splice(0..0, header);
        }
        self.pager_lines = lines;
        self.pager_links = build_link_index(&self.pager_lines);
        self.pager_sections = build_section_index(&self.pager_lines);
        self.pager_scroll = 0;
        self.pager_search.clear();
        self.pager_matches.clear();
        self.pager_match_idx = 0;
        self.pager_search_typing = false;
        self.pager_link_idx = None;
        self.outline_selected = 0;
        self.mode = Mode::Pager;
    }

    fn reload_watched(&mut self) {
        if let Some(path) = self.watched_path.clone() {
            if let Ok(src) = fs::read_to_string(&path) {
                let lang = non_md_lang(&path);
                let rendered_src = match lang {
                    Some(l) => format!("```{}\n{}\n```", l, src.trim_end()),
                    None => src,
                };
                let mut lines = wrap_lines(render_markdown(&rendered_src), self.wrap_width);
                if let Some(t) = &self.pager_title.clone() {
                    let header = Self::title_lines(t);
                    lines.splice(0..0, header);
                }
                self.pager_lines = lines;
                self.pager_links = build_link_index(&self.pager_lines);
                self.pager_sections = build_section_index(&self.pager_lines);
                let max = self.pager_lines.len().saturating_sub(self.pager_height());
                self.pager_scroll = self.pager_scroll.min(max);
            }
        }
    }

    fn start_watch(&mut self, path: PathBuf) {
        // Canonicalize so we always have an absolute path to compare against
        // notify's absolute-path events.
        let abs = path.canonicalize().unwrap_or_else(|_| {
            std::env::current_dir().unwrap_or_default().join(&path)
        });

        let (tx, rx) = mpsc::channel::<()>();
        let watch_path = abs.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if !matches!(ev.kind, EventKind::Access(_)) {
                    if ev.paths.iter().any(|p| p == &watch_path) {
                        let _ = tx.send(());
                    }
                }
            }
        });
        if let Ok(ref mut w) = watcher {
            let parent = abs.parent().unwrap_or(std::path::Path::new("."));
            let _ = w.watch(parent, RecursiveMode::NonRecursive);
        }
        self._watcher = watcher.ok();
        self.watch_rx = Some(rx);
        self.watched_path = Some(abs);
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn stop_watch(&mut self) {
        self._watcher = None;
        self.watch_rx = None;
        self.watched_path = None;
    }

    fn compute_pager_matches(&mut self) {
        let q = self.pager_search.to_lowercase();
        self.pager_matches = if q.is_empty() {
            Vec::new()
        } else {
            let mut matches = Vec::new();
            let mut buf = String::new();
            for (i, l) in self.pager_lines.iter().enumerate() {
                l.write_plain_into(&mut buf);
                if buf.to_lowercase().contains(&q) {
                    matches.push(i);
                }
            }
            matches
        };
        self.pager_match_idx = 0;
        if let Some(&first) = self.pager_matches.first() {
            self.scroll_to_line(first);
        }
    }

    fn scroll_to_line(&mut self, line_idx: usize) {
        let h = self.pager_height();
        if line_idx < self.pager_scroll || line_idx >= self.pager_scroll + h {
            self.pager_scroll = line_idx.saturating_sub(h / 4);
        }
    }

    fn pager_next_match(&mut self) {
        if self.pager_matches.is_empty() { return; }
        self.pager_match_idx = (self.pager_match_idx + 1) % self.pager_matches.len();
        let line = self.pager_matches[self.pager_match_idx];
        self.scroll_to_line(line);
    }

    fn pager_prev_match(&mut self) {
        if self.pager_matches.is_empty() { return; }
        self.pager_match_idx = self.pager_match_idx
            .checked_sub(1)
            .unwrap_or(self.pager_matches.len() - 1);
        let line = self.pager_matches[self.pager_match_idx];
        self.scroll_to_line(line);
    }

    fn link_next(&mut self) {
        if self.pager_links.is_empty() { return; }
        let next = match self.pager_link_idx {
            None => self.pager_links.iter()
                .position(|(line, _)| *line >= self.pager_scroll)
                .unwrap_or(0),
            Some(i) => (i + 1) % self.pager_links.len(),
        };
        self.pager_link_idx = Some(next);
        let line = self.pager_links[next].0;
        self.scroll_to_line(line);
    }

    fn link_prev(&mut self) {
        if self.pager_links.is_empty() { return; }
        let prev = match self.pager_link_idx {
            None => {
                let bottom = self.pager_scroll + self.pager_height();
                self.pager_links.iter().rposition(|(line, _)| *line < bottom)
                    .unwrap_or(self.pager_links.len() - 1)
            }
            Some(0) => self.pager_links.len() - 1,
            Some(i) => i - 1,
        };
        self.pager_link_idx = Some(prev);
        let line = self.pager_links[prev].0;
        self.scroll_to_line(line);
    }

    fn section_next(&mut self) {
        if let Some(&(line, _)) = self.pager_sections.iter().find(|(l, _)| *l > self.pager_scroll) {
            self.scroll_to_line(line);
        }
    }

    fn section_prev(&mut self) {
        if let Some(&(line, _)) = self.pager_sections.iter().rfind(|(l, _)| *l < self.pager_scroll) {
            self.scroll_to_line(line);
        }
    }

    fn enter_outline(&mut self) {
        if self.pager_sections.is_empty() { return; }
        self.outline_selected = self.pager_sections.iter()
            .rposition(|(l, _)| *l <= self.pager_scroll)
            .unwrap_or(0);
        self.mode = Mode::Outline;
    }

    fn list_height(&self) -> usize { self.size.1.saturating_sub(5) as usize }
    fn pager_height(&self) -> usize { self.size.1.saturating_sub(3) as usize }

    fn ensure_selected_visible(&mut self) {
        let h = self.list_height().max(1);
        if self.selected < self.list_scroll {
            self.list_scroll = self.selected;
        } else if self.selected >= self.list_scroll + h {
            self.list_scroll = self.selected + 1 - h;
        }
    }

    // ── draw ──────────────────────────────────────────────────────────────────

    fn draw(&self) -> io::Result<()> {
        let mut out = io::stdout();
        queue!(out, terminal::Clear(ClearType::All), cursor::MoveTo(0, 0))?;
        match self.mode {
            Mode::List | Mode::Search => self.draw_list(&mut out)?,
            Mode::Pager => self.draw_pager(&mut out)?,
            Mode::Outline => { self.draw_pager(&mut out)?; self.draw_outline(&mut out)?; }
            Mode::Help => self.draw_help(&mut out)?,
        }
        out.flush()
    }

    fn draw_list(&self, out: &mut impl Write) -> io::Result<()> {
        let w = self.size.0 as usize;
        queue!(out, cursor::MoveTo(0, 0),
            style::PrintStyledContent(" mdv ".with(Color::Black).on(ACCENT).attribute(Attribute::Bold)),
            cursor::MoveToNextLine(1))?;

        let count_line = if self.query.is_empty() {
            format!(" {} documents", self.files.len())
        } else {
            let n = self.visible.len();
            format!(" {} total  │  {} matches for {:?}", self.files.len(), n, self.query)
        };
        queue!(out, style::PrintStyledContent(count_line.with(SUBTITLE)),
            cursor::MoveToNextLine(1), cursor::MoveToNextLine(1))?;

        let items_visible = self.list_height();
        for (row, item) in self.visible.iter().skip(self.list_scroll).take(items_visible).enumerate() {
            let abs_idx = self.list_scroll + row;
            let is_sel = abs_idx == self.selected;
            let y = 3 + row as u16;
            queue!(out, cursor::MoveTo(0, y))?;

            match item {
                VisibleItem::Dir { path, depth, expanded } => {
                    let name = path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    let indent = "  ".repeat(*depth);
                    let arrow = if *expanded { "▼ " } else { "▶ " };
                    let label = format!("{}{}{}/", indent, arrow, name);
                    if is_sel {
                        queue!(out,
                            style::PrintStyledContent("│ ".with(ACCENT)),
                            style::PrintStyledContent(label.with(ACCENT).attribute(Attribute::Bold)))?;
                    } else {
                        queue!(out,
                            style::PrintStyledContent("  ".with(DIM)),
                            style::PrintStyledContent(label.with(SUBTITLE)))?;
                    }
                }
                VisibleItem::File { file_idx, depth } => {
                    let entry = &self.files[*file_idx];
                    let label = if !self.query.is_empty() {
                        entry.display_name().to_string()
                    } else {
                        let name = entry.path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| entry.display_name().to_string());
                        format!("{}{}", "  ".repeat(*depth), name)
                    };
                    let meta = entry.meta.as_str();
                    if is_sel {
                        queue!(out,
                            style::PrintStyledContent("│ ".with(ACCENT)),
                            style::PrintStyledContent(label.with(Color::White).attribute(Attribute::Bold)),
                            style::PrintStyledContent(meta.with(DIM)))?;
                    } else {
                        queue!(out,
                            style::PrintStyledContent("  ".with(DIM)),
                            style::PrintStyledContent(label.with(Color::White)),
                            style::PrintStyledContent(meta.with(DIM)))?;
                    }
                }
            }
            queue!(out, terminal::Clear(ClearType::UntilNewLine))?;
        }

        let footer_y = self.size.1.saturating_sub(2);
        queue!(out, cursor::MoveTo(0, footer_y),
            style::PrintStyledContent("─".repeat(w).with(DIM)),
            cursor::MoveToNextLine(1))?;

        match self.mode {
            Mode::Search => {
                queue!(out,
                    style::PrintStyledContent("Find: ".with(Color::Yellow).attribute(Attribute::Bold)),
                    style::PrintStyledContent(self.query.as_str().with(Color::White)),
                    style::PrintStyledContent("  enter open • esc cancel • ↑/↓ choose".with(DIM)))?;
            }
            _ => {
                let hh = if self.show_hidden { "b hide hidden" } else { "b show hidden" };
                queue!(out, style::PrintStyledContent(
                    format!("/ search • esc clear • r refresh • {} • q quit • ? more", hh).with(DIM)))?;
            }
        }
        Ok(())
    }

    fn draw_pager(&self, out: &mut impl Write) -> io::Result<()> {
        let h = self.pager_height();
        let w = self.size.0 as usize;
        let cur_match_line = self.pager_matches.get(self.pager_match_idx).copied();
        let sel_link = self.pager_link_idx.and_then(|i| self.pager_links.get(i));

        for (row, line) in self.pager_lines.iter().skip(self.pager_scroll).take(h).enumerate() {
            let abs_line = self.pager_scroll + row;
            queue!(out, cursor::MoveTo(0, row as u16))?;

            // pager_matches is sorted (built from an enumerated iterator), so
            // a binary search beats a linear scan per rendered line.
            let has_match = !self.pager_search.is_empty()
                && self.pager_matches.binary_search(&abs_line).is_ok();

            let display_line: Cow<StyledLine> = if has_match {
                let is_cur = cur_match_line == Some(abs_line);
                Cow::Owned(highlight_matches(line, &self.pager_search, is_cur))
            } else {
                Cow::Borrowed(line)
            };

            for (text, cs, link) in &display_line.segments {
                let mut draw_cs = *cs;
                // Highlight the focused link's segments on its line.
                if let Some((sel_line, sel_url)) = sel_link {
                    if abs_line == *sel_line {
                        if link.as_deref() == Some(sel_url.as_str()) {
                            draw_cs.background_color = Some(LINK_SEL_BG);
                            draw_cs.attributes.set(Attribute::Bold);
                        }
                    }
                }
                queue!(out, style::PrintStyledContent(style::StyledContent::new(draw_cs, text.as_str())))?;
            }
            queue!(out, terminal::Clear(ClearType::UntilNewLine))?;
        }

        let total = self.pager_lines.len();
        let pct = if total == 0 { 100 } else { ((self.pager_scroll + h).min(total) * 100) / total };

        let footer_y = self.size.1.saturating_sub(2);
        queue!(out, cursor::MoveTo(0, footer_y),
            style::PrintStyledContent("─".repeat(w).with(DIM)),
            cursor::MoveToNextLine(1))?;

        if let Some((msg, at)) = &self.status_msg {
            if at.elapsed() < Duration::from_secs(2) {
                queue!(out, style::PrintStyledContent(
                    format!("  {}", msg).with(Color::Rgb { r: 100, g: 220, b: 120 }).attribute(Attribute::Bold)))?;
                return Ok(());
            }
        }

        if let Some((_, url)) = sel_link {
            let web = is_web_url(url);
            let hints = if web {
                "  tab next • shift-tab prev • enter open • y copy  "
            } else {
                "  tab next • shift-tab prev • y copy  "
            };
            let max_url = w.saturating_sub(hints.len());
            let display_url = if url.len() > max_url && max_url > 3 {
                format!("{}…", &url[..max_url - 1])
            } else {
                url.clone()
            };
            let url_style = if web { LINK_COLOR } else { DIM };
            queue!(out,
                style::PrintStyledContent(hints.with(DIM)),
                style::PrintStyledContent(display_url.with(url_style).attribute(Attribute::Underlined)))?;
        } else if self.pager_search_typing {
            queue!(out,
                style::PrintStyledContent("/".with(Color::Yellow).attribute(Attribute::Bold)),
                style::PrintStyledContent(self.pager_search.as_str().with(Color::White)),
                style::PrintStyledContent("  enter confirm • esc cancel".with(DIM)))?;
        } else if !self.pager_search.is_empty() {
            let match_info = if self.pager_matches.is_empty() {
                "no matches".to_string()
            } else {
                format!("{}/{}", self.pager_match_idx + 1, self.pager_matches.len())
            };
            queue!(out,
                style::PrintStyledContent(format!("/{} ", self.pager_search).with(Color::Yellow)),
                style::PrintStyledContent(match_info.with(SUBTITLE)),
                style::PrintStyledContent("  n next • N prev • esc clear".with(DIM)))?;
        } else {
            let link_hint = if !self.pager_links.is_empty() { " • tab links" } else { "" };
            let sec_hint = if !self.pager_sections.is_empty() { " • [/] sections • S outline" } else { "" };
            queue!(out, style::PrintStyledContent(
                format!("  j/k scroll • / search • q back  {}%{}{}", pct, link_hint, sec_hint).with(DIM)))?;
        }
        Ok(())
    }

    fn draw_outline(&self, out: &mut impl Write) -> io::Result<()> {
        let sw = self.size.0 as usize;
        let sh = self.size.1 as usize;

        let box_w = (sw / 2).max(40).min(sw.saturating_sub(4));
        let inner = box_w.saturating_sub(2); // width inside the borders
        let max_rows = sh.saturating_sub(6);
        let visible_count = self.pager_sections.len().min(max_rows);

        let x = ((sw.saturating_sub(box_w)) / 2) as u16;
        let y = ((sh.saturating_sub(visible_count + 3)) / 2) as u16;

        let scroll = if self.outline_selected >= visible_count {
            self.outline_selected + 1 - visible_count
        } else {
            0
        };

        let title = " Sections ";
        let top = format!("┌{}{:─<pad$}┐", title, "", pad = inner.saturating_sub(title.len()));
        queue!(out, cursor::MoveTo(x, y), style::PrintStyledContent(top.with(ACCENT)))?;

        for row in 0..visible_count {
            let abs = scroll + row;
            let (_, heading) = &self.pager_sections[abs];
            let is_sel = abs == self.outline_selected;

            let depth = heading.chars().take_while(|&c| c == '#').count().saturating_sub(1);
            let text = heading.trim_start_matches('#').trim_start();
            let raw = format!("{}{}", "  ".repeat(depth), text);
            let label = if raw.chars().count() > inner.saturating_sub(3) {
                format!("{}…", raw.chars().take(inner.saturating_sub(4)).collect::<String>())
            } else {
                raw
            };

            queue!(out, cursor::MoveTo(x, y + 1 + row as u16))?;
            if is_sel {
                queue!(out,
                    style::PrintStyledContent("│".with(ACCENT)),
                    style::PrintStyledContent(
                        format!(" ▶ {:<w$}", label, w = inner.saturating_sub(3))
                            .with(Color::White).attribute(Attribute::Bold)),
                    style::PrintStyledContent("│".with(ACCENT)))?;
            } else {
                queue!(out,
                    style::PrintStyledContent("│".with(ACCENT)),
                    style::PrintStyledContent(
                        format!("   {:<w$}", label, w = inner.saturating_sub(3))
                            .with(SUBTITLE)),
                    style::PrintStyledContent("│".with(ACCENT)))?;
            }
        }

        let bot_y = y + 1 + visible_count as u16;
        queue!(out,
            cursor::MoveTo(x, bot_y),
            style::PrintStyledContent(format!("└{:─<w$}┘", "", w = inner).with(ACCENT)),
            cursor::MoveTo(x, bot_y + 1),
            style::PrintStyledContent(
                format!("{:<w$}", "  j/k · Enter jump · Esc close", w = box_w).with(DIM)))?;

        Ok(())
    }

    fn draw_help(&self, out: &mut impl Write) -> io::Result<()> {
        let w = self.size.0 as usize;
        queue!(out, cursor::MoveTo(0, 0),
            style::PrintStyledContent(" mdv ".with(Color::Black).on(ACCENT).attribute(Attribute::Bold)),
            cursor::MoveToNextLine(1), cursor::MoveToNextLine(1))?;

        let rows: &[(&str, &str)] = &[
            ("Browser", ""),
            ("───────────────────────────────", ""),
            ("j / ↓  k / ↑", "navigate"),
            ("h / ←", "collapse folder"),
            ("l / →  Enter", "expand folder / open file"),
            ("J / K", "jump 5"),
            ("/", "search files"),
            ("Esc", "clear search / back to tree"),
            ("r", "refresh"),
            ("b", "toggle hidden files"),
            ("q / Ctrl-C", "quit"),
            ("?", "toggle help"),
            ("", ""),
            ("Pager", ""),
            ("───────────────────────────────", ""),
            ("j/k  J/K  ↑/↓", "scroll / jump 5"),
            ("Ctrl-d / Ctrl-u", "half page"),
            ("g / G", "top / bottom"),
            ("/", "search in document"),
            ("n / N", "next / prev match"),
            ("Tab / Shift-Tab", "next / prev link"),
            ("Enter", "open focused link in browser"),
            ("y", "copy focused link URL"),
            ("] / [", "next / prev section"),
            ("S", "section outline"),
            ("Esc / q", "clear search / back"),
        ];

        for (key, desc) in rows {
            if key.is_empty() {
                queue!(out, cursor::MoveToNextLine(1))?;
            } else if desc.is_empty() {
                queue!(out,
                    style::PrintStyledContent(format!("  {}", key).with(HEADING_COLOR).attribute(Attribute::Bold)),
                    cursor::MoveToNextLine(1))?;
            } else {
                queue!(out,
                    style::PrintStyledContent(format!("  {:<22}", key).with(ACCENT)),
                    style::PrintStyledContent(desc.with(Color::White)),
                    cursor::MoveToNextLine(1))?;
            }
        }

        let footer_y = self.size.1.saturating_sub(2);
        queue!(out, cursor::MoveTo(0, footer_y),
            style::PrintStyledContent("─".repeat(w).with(DIM)),
            cursor::MoveToNextLine(1),
            style::PrintStyledContent("  q / ? / esc  back".with(DIM)))?;
        Ok(())
    }

    // ── events ────────────────────────────────────────────────────────────────

    fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        if ctrl && code == KeyCode::Char('c') { return true; }

        match self.mode {
            Mode::Help => match code {
                KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Esc => { self.mode = Mode::List; }
                _ => {}
            },

            Mode::Pager => {
                if self.pager_search_typing {
                    match code {
                        KeyCode::Esc => {
                            self.pager_search.clear();
                            self.pager_matches.clear();
                            self.pager_search_typing = false;
                        }
                        KeyCode::Enter => {
                            self.pager_search_typing = false;
                            self.compute_pager_matches();
                        }
                        KeyCode::Backspace => {
                            self.pager_search.pop();
                            self.compute_pager_matches();
                        }
                        KeyCode::Char(c) => {
                            self.pager_search.push(c);
                            self.compute_pager_matches();
                        }
                        _ => {}
                    }
                    return false;
                }

                let h = self.pager_height();
                let max = self.pager_lines.len().saturating_sub(h);
                match code {
                    KeyCode::Tab => self.link_next(),
                    KeyCode::BackTab => self.link_prev(),
                    KeyCode::Enter => {
                        if let Some(i) = self.pager_link_idx {
                            let url = self.pager_links[i].1.clone();
                            if is_web_url(&url) {
                                open_url(&url);
                                self.set_status("Opening in browser…");
                            }
                        }
                    }
                    KeyCode::Char('y') => {
                        if let Some(i) = self.pager_link_idx {
                            let url = self.pager_links[i].1.clone();
                            if copy_to_clipboard(&url) {
                                self.set_status("Copied to clipboard");
                            } else {
                                self.set_status("Copy failed — no clipboard tool found");
                            }
                        }
                    }
                    KeyCode::Char('/') => {
                        self.pager_search.clear();
                        self.pager_matches.clear();
                        self.pager_search_typing = true;
                    }
                    KeyCode::Char('n') => self.pager_next_match(),
                    KeyCode::Char('N') => self.pager_prev_match(),
                    KeyCode::Char(']') => self.section_next(),
                    KeyCode::Char('[') => self.section_prev(),
                    KeyCode::Char('S') => self.enter_outline(),
                    KeyCode::Char('J') => { self.pager_scroll = (self.pager_scroll + 5).min(max); }
                    KeyCode::Char('K') => { self.pager_scroll = self.pager_scroll.saturating_sub(5); }
                    KeyCode::Char('j') | KeyCode::Down => { self.pager_scroll = (self.pager_scroll + 1).min(max); }
                    KeyCode::Char('k') | KeyCode::Up => { self.pager_scroll = self.pager_scroll.saturating_sub(1); }
                    KeyCode::Char('d') if ctrl => { self.pager_scroll = (self.pager_scroll + h / 2).min(max); }
                    KeyCode::Char('u') if ctrl => { self.pager_scroll = self.pager_scroll.saturating_sub(h / 2); }
                    KeyCode::PageDown => { self.pager_scroll = (self.pager_scroll + h).min(max); }
                    KeyCode::PageUp => { self.pager_scroll = self.pager_scroll.saturating_sub(h); }
                    KeyCode::Char('G') | KeyCode::End => { self.pager_scroll = max; }
                    KeyCode::Char('g') | KeyCode::Home => { self.pager_scroll = 0; }
                    KeyCode::Esc => {
                        if self.pager_link_idx.is_some() {
                            self.pager_link_idx = None;
                        } else if !self.pager_search.is_empty() {
                            self.pager_search.clear();
                            self.pager_matches.clear();
                        } else {
                            self.stop_watch();
                            self.mode = Mode::List;
                        }
                    }
                    KeyCode::Char('q') => {
                        self.pager_link_idx = None;
                        self.stop_watch();
                        self.mode = Mode::List;
                    }
                    _ => {}
                }
            }

            Mode::Outline => match code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('S') => { self.mode = Mode::Pager; }
                KeyCode::Char('j') | KeyCode::Down => {
                    if self.outline_selected + 1 < self.pager_sections.len() {
                        self.outline_selected += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.outline_selected = self.outline_selected.saturating_sub(1);
                }
                KeyCode::Enter => {
                    let line = self.pager_sections[self.outline_selected].0;
                    self.scroll_to_line(line);
                    self.mode = Mode::Pager;
                }
                _ => {}
            },

            Mode::Search => match code {
                KeyCode::Esc => {
                    self.query.clear();
                    self.mode = Mode::List;
                    self.rebuild_visible_reset();
                }
                KeyCode::Enter => { self.toggle_or_open(); }
                KeyCode::Backspace => { self.query.pop(); self.rebuild_visible(); }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.selected + 1 < self.visible.len() { self.selected += 1; self.ensure_selected_visible(); }
                }
                KeyCode::Up | KeyCode::Char('k') => { self.selected = self.selected.saturating_sub(1); self.ensure_selected_visible(); }
                KeyCode::Char(c) => { self.query.push(c); self.rebuild_visible(); }
                _ => {}
            },

            Mode::List => match code {
                KeyCode::Char('q') => return true,
                KeyCode::Char('?') => self.mode = Mode::Help,
                KeyCode::Char('/') => { self.mode = Mode::Search; }
                KeyCode::Char('r') => { self.reload_files(); self.rebuild_visible_reset(); }
                KeyCode::Char('b') => {
                    self.show_hidden = !self.show_hidden;
                    self.reload_files();
                    self.rebuild_visible_reset();
                }
                KeyCode::Esc => { self.query.clear(); self.rebuild_visible_reset(); }
                KeyCode::Char('J') => {
                    self.selected = (self.selected + 5).min(self.visible.len().saturating_sub(1));
                    self.ensure_selected_visible();
                }
                KeyCode::Char('K') => { self.selected = self.selected.saturating_sub(5); self.ensure_selected_visible(); }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.selected + 1 < self.visible.len() { self.selected += 1; self.ensure_selected_visible(); }
                }
                KeyCode::Up | KeyCode::Char('k') => { self.selected = self.selected.saturating_sub(1); self.ensure_selected_visible(); }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.toggle_or_open(),
                KeyCode::Left | KeyCode::Char('h') => self.collapse_current(),
                _ => {}
            },
        }
        false
    }

    fn handle_scroll(&mut self, down: bool, amount: u16) {
        let n = amount as usize;
        match self.mode {
            Mode::Pager => {
                let h = self.pager_height();
                let max = self.pager_lines.len().saturating_sub(h);
                if down { self.pager_scroll = (self.pager_scroll + n).min(max); }
                else { self.pager_scroll = self.pager_scroll.saturating_sub(n); }
            }
            Mode::List | Mode::Search => {
                if down {
                    if self.selected + n < self.visible.len() { self.selected += n; }
                    else { self.selected = self.visible.len().saturating_sub(1); }
                } else {
                    self.selected = self.selected.saturating_sub(n);
                }
                self.ensure_selected_visible();
            }
            _ => {}
        }
    }

    fn run(&mut self) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, terminal::EnterAlternateScreen, cursor::Hide, EnableMouseCapture)?;

        let result = self.event_loop();

        execute!(out, DisableMouseCapture, terminal::LeaveAlternateScreen, cursor::Show)?;
        terminal::disable_raw_mode()?;
        result
    }

    fn event_loop(&mut self) -> io::Result<()> {
        let mut needs_draw = true;
        loop {
            // Check for file-change notifications from the watcher thread.
            let file_changed = self.watch_rx.as_ref()
                .map(|rx| rx.try_recv().is_ok())
                .unwrap_or(false);
            if file_changed {
                if let Some(rx) = &self.watch_rx {
                    while rx.try_recv().is_ok() {}
                }
                self.reload_watched();
                self.set_status("Reloaded");
                needs_draw = true;
            }

            // Expire status message and trigger a redraw when it lapses.
            if let Some((_, at)) = &self.status_msg {
                if at.elapsed() >= Duration::from_secs(2) {
                    self.status_msg = None;
                    needs_draw = true;
                }
            }

            if needs_draw {
                self.size = terminal::size()?;
                self.draw()?;
                needs_draw = false;
            }

            if event::poll(Duration::from_millis(250))? {
                match event::read()? {
                    Event::Key(k) => {
                        if self.handle_key(k.code, k.modifiers) { break; }
                        needs_draw = true;
                    }
                    Event::Mouse(me) => match me.kind {
                        MouseEventKind::ScrollDown => { self.handle_scroll(true, 3); needs_draw = true; }
                        MouseEventKind::ScrollUp => { self.handle_scroll(false, 3); needs_draw = true; }
                        _ => {}
                    },
                    Event::Resize(w, h) => {
                        self.size = (w, h);
                        self.wrap_width = (w as usize).saturating_sub(4).max(40);
                        needs_draw = true;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

// ── entry point ───────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    use std::io::Read as _;
    let args = parse_args();

    match args.file.as_deref() {
        Some("-") => {
            let mut src = String::new();
            io::stdin().read_to_string(&mut src)?;
            let mut app = App::new(args.show_hidden);
            app.open_src(src, None, None);
            app.run()
        }
        Some(path) => {
            let pb = PathBuf::from(path);
            let src = fs::read_to_string(&pb)
                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{path}: {e}")))?;
            let lang = non_md_lang(&pb);
            let render_src = match lang {
                Some(l) => format!("```{}\n{}\n```", l, src.trim_end()),
                None => src,
            };
            let term_w = args.width.unwrap_or_else(|| {
                terminal::size().map(|(w, _)| w as usize).unwrap_or(80)
            });
            let lines = wrap_lines(render_markdown(&render_src), term_w.saturating_sub(4).max(40));
            let mut out = io::stdout();
            for line in &lines {
                for (text, cs, _) in &line.segments {
                    queue!(out, style::PrintStyledContent(style::StyledContent::new(*cs, text.as_str())))?;
                }
                queue!(out, style::Print("\n"))?;
            }
            out.flush()
        }
        None => {
            let mut app = App::new(args.show_hidden);
            if let Some(w) = args.width {
                app.wrap_width = w;
            }
            app.run()
        }
    }
}
