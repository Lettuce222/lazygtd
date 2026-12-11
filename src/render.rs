use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

const HEADING: Style = Style::new()
    .fg(Color::Rgb(122, 162, 247))
    .add_modifier(Modifier::BOLD);
const ACCENT: Style = Style::new().fg(Color::Rgb(125, 207, 255));
const MUTED: Style = Style::new().fg(Color::Rgb(169, 177, 214));
const CODE: Style = Style::new().fg(Color::Rgb(158, 206, 106));

/// Format the spec's Markdown subset for the terminal. No URI is opened and no
/// control character from the input is emitted. Tables use visible columns,
/// not bytes or scalar counts, and wrap cells independently.
pub(crate) fn markdown(source: &str, inner_width: u16) -> Vec<Line<'static>> {
    markdown_links(source, inner_width, &mut Links::default())
}

/// What a click on a cell of Details acts on: a link opens, code is copied.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Link(String),
    /// The text of an inline code span or of a whole code block, as written.
    Code(String),
}

/// How link targets and code are drawn. By default a link is accented like
/// any URL and code is green. A tagging pass instead gives each link and each
/// piece of code its own colour in the same layout, so a cell of that drawing
/// tells what was under a click.
#[derive(Clone, Default)]
pub(crate) struct Links {
    tagged: Option<Vec<Target>>,
    /// The text of every piece of code drawn, when asked for.
    codes: Option<Vec<String>>,
}

impl Links {
    pub(crate) fn tagging() -> Self {
        Links {
            tagged: Some(Vec::new()),
            codes: None,
        }
    }

    pub(crate) fn is_tagging(&self) -> bool {
        self.tagged.is_some()
    }

    /// What a cell drawn by a tagging pass belongs to.
    pub(crate) fn target(&self, fg: Color) -> Option<&Target> {
        match (fg, &self.tagged) {
            (Color::Indexed(i), Some(targets)) => targets.get(usize::from(i)),
            _ => None,
        }
    }

    /// The colour that tags `target`, while tagging. 256 targets fit in the
    /// indexed palette; later ones are not clickable.
    fn tag(&mut self, target: Target) -> Option<Color> {
        let targets = self.tagged.as_mut()?;
        let tag = u8::try_from(targets.len()).ok()?;
        targets.push(target);
        Some(Color::Indexed(tag))
    }

    /// How a link to `url` draws its label and its target.
    fn styles(&mut self, url: &str, base: Style) -> (Style, Style) {
        match self.tag(Target::Link(url.to_owned())) {
            Some(tag) => (base.fg(tag), base.fg(tag)),
            None => (base, base.patch(ACCENT)),
        }
    }

    /// How code reading `text` is drawn on top of `base`.
    fn code(&mut self, text: &str, base: Style) -> Style {
        if let Some(codes) = &mut self.codes {
            codes.push(text.to_owned());
        }
        let style = base.patch(CODE);
        match self.tag(Target::Code(text.to_owned())) {
            Some(tag) => style.fg(tag),
            None => style,
        }
    }
}

/// The code in `source`, inline spans and whole blocks, from its top.
pub(crate) fn codes(source: &str) -> Vec<String> {
    let mut links = Links {
        tagged: None,
        codes: Some(Vec::new()),
    };
    markdown_links(source, 80, &mut links);
    links.codes.unwrap_or_default()
}

/// `markdown`, with links drawn as `links` says.
pub(crate) fn markdown_links(
    source: &str,
    inner_width: u16,
    links: &mut Links,
) -> Vec<Line<'static>> {
    let source: String = source
        .chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let lines: Vec<_> = source.split_terminator('\n').collect();
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(&line) = lines.get(index) {
        if let Some((mark, count, info)) = marker(line) {
            let info = info.trim();
            if !info.is_empty() {
                out.push(Line::styled(info.to_owned(), MUTED));
            }
            index += 1;
            // The block runs to its closing fence, or to the end.
            let start = index;
            while let Some(&inside) = lines.get(index) {
                if let Some((c, n, info)) = marker(inside)
                    && c == mark
                    && n >= count
                    && info.trim().is_empty()
                {
                    break;
                }
                index += 1;
            }
            let block = &lines[start..index];
            push_code(&mut out, block, links);
            index += 1;
            continue;
        }
        let table_header = cells(line);
        if let Some(header) = table_header
            && let Some(separator) = lines.get(index + 1).and_then(|s| cells(s))
            && header.len() == separator.len()
            && separator.iter().all(|cell| align(cell).is_some())
        {
            let alignments: Vec<_> = separator.iter().filter_map(|s| align(s)).collect();
            index += 2;
            let mut table = vec![header];
            while let Some(row) = lines.get(index).and_then(|s| cells(s)) {
                if row.len() != alignments.len() {
                    break;
                }
                table.push(row);
                index += 1;
            }
            render_table(&table, &alignments, inner_width.into(), &mut out, links);
            continue;
        }
        let trim = line.trim_start();
        if let Some((prefix, rest)) = trim.split_once(' ')
            && (1..=6).contains(&prefix.len())
            && prefix.bytes().all(|b| b == b'#')
        {
            out.push(Line::from(styled_inline(rest.trim(), HEADING, links)));
        } else if !trim.is_empty()
            && lines.get(index + 1).is_some_and(|next| {
                let next = next.trim();
                !next.is_empty()
                    && (next.bytes().all(|b| b == b'=') || next.bytes().all(|b| b == b'-'))
            })
        {
            out.push(Line::from(styled_inline(trim, HEADING, links)));
            index += 1;
        } else if let Some(first) = indented(line) {
            // Consecutive indented lines are one block.
            let mut block = vec![first];
            while let Some(next) = lines.get(index + 1).and_then(|l| indented(l)) {
                block.push(next);
                index += 1;
            }
            push_code(&mut out, &block, links);
        } else if let Some((prefix, rest)) = list_item(line) {
            let mut spans = vec![Span::styled(prefix, ACCENT)];
            spans.extend(styled_inline(rest, Style::default(), links));
            out.push(Line::from(spans));
        } else {
            out.push(Line::from(styled_inline(line, Style::default(), links)));
        }
        index += 1;
    }
    out
}

/// One message of an item's conversation, as Details shows it.
pub(crate) struct Turn<'a> {
    pub user: bool,
    /// Who wrote it, with where the user's words went.
    pub label: &'a str,
    pub body: &'a str,
}

/// The user's words: a thick bar and a raised background, like a prompt.
const USER_BAR: Style = Style::new().fg(Color::Rgb(122, 162, 247));
const USER_BG: Color = Color::Rgb(52, 59, 88);
/// The agent's words: a thin green line on the plain background.
const AGENT_BAR: Style = Style::new().fg(Color::Rgb(115, 145, 80));
const AGENT_NAME: Style = Style::new()
    .fg(Color::Rgb(158, 206, 106))
    .add_modifier(Modifier::BOLD);

/// The conversation as blocks the eye tells apart without reading: each
/// message starts with its writer, every row carries a bar on the left (thick
/// and blue on a raised background for the user, thin and green for the agent),
/// and a blank row separates messages. Rows are wrapped here, not by the
/// paragraph, so a wrapped row keeps its bar and its background.
pub(crate) fn conversation(
    turns: &[Turn<'_>],
    inner_width: u16,
    links: &mut Links,
) -> Vec<Line<'static>> {
    let width = usize::from(inner_width);
    let body_width = width.saturating_sub(2).max(1);
    let mut out = Vec::new();
    for (i, turn) in turns.iter().enumerate() {
        if i > 0 {
            out.push(Line::default());
        }
        let (bar, base) = if turn.user {
            (
                Span::styled("▌ ", USER_BAR.bg(USER_BG)),
                Style::new().bg(USER_BG),
            )
        } else {
            (Span::styled("│ ", AGENT_BAR), Style::default())
        };
        let name = if turn.user {
            USER_BAR.bg(USER_BG).add_modifier(Modifier::BOLD)
        } else {
            AGENT_NAME
        };
        let header = Line::from(styled_inline(turn.label, name, links));
        let body = markdown_links(
            turn.body,
            u16::try_from(body_width).unwrap_or(u16::MAX),
            links,
        );
        for line in std::iter::once(header).chain(body) {
            for (used, spans) in wrap_cell(&line, body_width) {
                let mut row = vec![bar.clone()];
                row.extend(
                    spans
                        .into_iter()
                        .map(|s| Span::styled(s.content, base.patch(s.style))),
                );
                if turn.user {
                    // Fill to the border so the background reads as one block.
                    let pad = width.saturating_sub(2 + used);
                    row.push(Span::styled(" ".repeat(pad), base));
                }
                out.push(Line::from(row));
            }
        }
    }
    out
}

/// A code block, every line tagged with the whole block's text.
fn push_code(out: &mut Vec<Line<'static>>, block: &[&str], links: &mut Links) {
    let style = links.code(&block.join("\n"), Style::default());
    out.extend(
        block
            .iter()
            .map(|line| Line::styled(line.replace('\t', "    "), style)),
    );
}

/// The code of a line of an indented code block.
fn indented(line: &str) -> Option<&str> {
    line.strip_prefix("    ")
        .or_else(|| line.strip_prefix('\t'))
}

fn marker(line: &str) -> Option<(char, usize, &str)> {
    let s = line.trim_start_matches(' ');
    if line.len() - s.len() > 3 {
        return None;
    }
    let mark = s.chars().next()?;
    if !matches!(mark, '`' | '~') {
        return None;
    }
    let count = s.bytes().take_while(|&b| b == mark as u8).count();
    (count >= 3).then(|| (mark, count, &s[count..]))
}

fn list_item(line: &str) -> Option<(String, &str)> {
    let trim = line.trim_start_matches(' ');
    let indent = " ".repeat(line.len() - trim.len());
    for mark in ["- ", "+ ", "* "] {
        if let Some(rest) = trim.strip_prefix(mark) {
            let (mark, rest) = if let Some(rest) = rest.strip_prefix("[ ] ") {
                ("□ ", rest)
            } else if let Some(rest) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                ("✓ ", rest)
            } else {
                ("• ", rest)
            };
            return Some((format!("{indent}{mark}"), rest));
        }
    }
    let digits = trim.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && (trim[digits..].starts_with(". ") || trim[digits..].starts_with(") "))
    {
        return Some((
            format!("{indent}{}. ", &trim[..digits]),
            &trim[digits + 2..],
        ));
    }
    None
}

fn push(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
    } else {
        spans.push(Span::styled(text.to_owned(), style));
    }
}

fn styled_inline(mut input: &str, base: Style, links: &mut Links) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    while !input.is_empty() {
        // Skip the common non-Markdown region in one pass.
        let size = input
            .find(['`', '[', '<', '\\', '\t'])
            .unwrap_or(input.len())
            .min(bare_url_start(input).unwrap_or(input.len()));
        if size != 0 {
            push(&mut spans, &input[..size], base);
            input = &input[size..];
            continue;
        }
        if input.starts_with('\\')
            && let Some(c) = input.get(1..).and_then(|s| s.chars().next())
            && c.is_ascii_punctuation()
        {
            let end = 1 + c.len_utf8();
            push(&mut spans, &input[1..end], base);
            input = &input[end..];
            continue;
        }
        if input.starts_with('`') {
            let n = input.bytes().take_while(|&b| b == b'`').count();
            if let Some(end) = closing_ticks(&input[n..], n) {
                let code = &input[n..n + end];
                let style = links.code(code, base);
                push(&mut spans, code, style);
                input = &input[n + end + n..];
                continue;
            }
            push(&mut spans, &input[..n], base);
            input = &input[n..];
            continue;
        }
        if let Some(end) = bare_url(input) {
            let (_, target) = links.styles(&input[..end], base);
            push(&mut spans, &input[..end], target);
            input = &input[end..];
            continue;
        }
        if input.starts_with('[')
            && let Some((end, label, url)) = link(input)
        {
            let (shown, target) = links.styles(url, base);
            if label != url {
                push(&mut spans, label, shown);
                push(&mut spans, " (", shown);
                push(&mut spans, url, target);
                push(&mut spans, ")", shown);
            } else {
                push(&mut spans, url, target);
            }
            input = &input[end..];
            continue;
        }
        if input.starts_with('<')
            && let Some(end) = input[1..].find(['>', '<', ' '])
            && input.as_bytes().get(end + 1) == Some(&b'>')
            && (input[1..end + 1].contains("://") || input[1..end + 1].starts_with("mailto:"))
        {
            let (_, target) = links.styles(&input[1..end + 1], base);
            push(&mut spans, &input[1..end + 1], target);
            input = &input[end + 2..];
            continue;
        }
        let c = input.chars().next().expect("nonempty");
        let n = c.len_utf8();
        push(
            &mut spans,
            if c == '\t' { "    " } else { &input[..n] },
            base,
        );
        input = &input[n..];
    }
    spans
}

/// Schemes a bare URL in text starts with.
const BARE_SCHEMES: [&str; 3] = ["https://", "http://", "file://"];

/// Where the first bare URL in `s` starts, if one follows a non-word character.
fn bare_url_start(s: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = s[from..].find("://").map(|i| from + i) {
        for scheme in BARE_SCHEMES {
            let len = scheme.len() - 3;
            if i >= len
                && s.is_char_boundary(i - len)
                && s[i - len..].starts_with(scheme)
                && !s[..i - len]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                && bare_url(&s[i - len..]).is_some()
            {
                return Some(i - len);
            }
        }
        from = i + 3;
    }
    None
}

/// The length of the bare URL `s` starts with: ASCII up to a space or a
/// delimiter, without trailing punctuation or an unbalanced `)`.
fn bare_url(s: &str) -> Option<usize> {
    let scheme = BARE_SCHEMES.iter().find(|p| s.starts_with(**p))?;
    let mut end = s
        .find(|c: char| !c.is_ascii_graphic() || matches!(c, '<' | '>' | '"' | '`'))
        .unwrap_or(s.len());
    while end > scheme.len() {
        let url = &s[..end];
        let last = url.as_bytes()[end - 1];
        let unbalanced = last == b')' && url.matches(')').count() > url.matches('(').count();
        if unbalanced
            || matches!(
                last,
                b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'*' | b'_'
            )
        {
            end -= 1;
        } else {
            break;
        }
    }
    (end > scheme.len()).then_some(end)
}

fn closing_ticks(mut s: &str, n: usize) -> Option<usize> {
    let mut offset = 0;
    while let Some(start) = s.find('`') {
        let count = s[start..].bytes().take_while(|&b| b == b'`').count();
        if count == n {
            return Some(offset + start);
        }
        s = &s[start + count..];
        offset += start + count;
    }
    None
}

fn link(s: &str) -> Option<(usize, &str, &str)> {
    let close = s[1..].find([']', '['])? + 1;
    if !s[close..].starts_with("](") {
        return None;
    }
    let tail = &s[close + 2..];
    let start = tail.len() - tail.trim_start_matches(' ').len();
    let tail = &tail[start..];
    let depth_end = if let Some(angle) = tail.strip_prefix('<') {
        angle.find('>')? + 2
    } else {
        let mut depth = 0usize;
        let mut end = None;
        for (i, c) in tail.char_indices() {
            match c {
                ')' if depth == 0 => {
                    end = Some(i);
                    break;
                }
                ')' => depth -= 1,
                '(' => depth += 1,
                ' ' | '\t' if depth == 0 => {
                    end = Some(i);
                    break;
                }
                _ => {}
            }
        }
        end?
    };
    let dest = &tail[..depth_end];
    let url = dest
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(dest);
    if url.is_empty() || url.contains(['\t', '\n']) {
        return None;
    }
    let after = &tail[depth_end..];
    let rest = after.trim_start_matches(' ');
    let end = if rest.starts_with(')') {
        after.len() - rest.len() + 1
    } else if let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let tail = &rest[1..];
        let title_end = tail.find(quote)? + 2;
        let paren = rest[title_end..].trim_start_matches(' ');
        if !paren.starts_with(')') {
            return None;
        }
        after.len() - paren.len() + 1
    } else {
        return None;
    };
    Some((close + 2 + start + depth_end + end, &s[1..close], url))
}

fn cells(line: &str) -> Option<Vec<String>> {
    if !line.contains('|') {
        return None;
    }
    let line = line.trim();
    let mut raw = line.strip_prefix('|').unwrap_or(line);
    // A terminal pipe is a delimiter unless backslash-escaped.
    if let Some(before) = raw.strip_suffix('|')
        && before.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0
    {
        raw = before;
    }
    let mut rows = vec![String::new()];
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            rows.last_mut()?.push('|');
        } else if c == '|' {
            if rows.len() == 16 {
                return None;
            }
            rows.push(String::new());
        } else {
            rows.last_mut()?.push(c);
        }
    }
    (rows.len() >= 2).then(|| rows.into_iter().map(|s| s.trim().to_owned()).collect())
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

fn align(cell: &str) -> Option<Align> {
    let marks = cell.trim_matches(':');
    if marks.len() < 3 || !marks.bytes().all(|b| b == b'-') || cell.len() > marks.len() + 2 {
        return None;
    }
    Some(match (cell.starts_with(':'), cell.ends_with(':')) {
        (true, true) => Align::Center,
        (_, true) => Align::Right,
        _ => Align::Left,
    })
}

fn wrap_cell(line: &Line<'static>, width: usize) -> Vec<(usize, Vec<Span<'static>>)> {
    let mut rows = vec![(0, Vec::new())];
    for g in line.styled_graphemes(Style::default()) {
        let w = Span::raw(g.symbol).width();
        if rows.last().is_some_and(|r| r.0 > 0 && r.0 + w > width) {
            rows.push((0, Vec::new()));
        }
        let row = rows.last_mut().expect("seeded");
        row.0 += w;
        push(&mut row.1, g.symbol, g.style);
    }
    rows
}

fn render_table(
    rows: &[Vec<String>],
    alignments: &[Align],
    width: usize,
    out: &mut Vec<Line<'static>>,
    links: &mut Links,
) {
    let n = alignments.len();
    let formatted: Vec<Vec<Line<'static>>> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .map(|s| {
                    Line::from(styled_inline(
                        s,
                        if i == 0 { HEADING } else { Style::default() },
                        links,
                    ))
                })
                .collect()
        })
        .collect();
    // Side-by-side columns need two visible cells each plus a three-cell separator.
    let rule_width = 3 * (n - 1);
    let available = width.saturating_sub(rule_width);
    if available < n * 2 {
        for (i, row) in formatted.iter().enumerate() {
            if i == 0 {
                continue;
            }
            for (label, value) in formatted[0].iter().zip(row) {
                let mut spans = label.spans.clone();
                push(&mut spans, ": ", MUTED);
                spans.extend(value.spans.clone());
                out.push(Line::from(spans));
            }
            out.push(Line::default());
        }
        if rows.len() == 1 {
            out.extend(formatted.into_iter().flatten());
        }
        return;
    }
    let wishes: Vec<_> = (0..n)
        .map(|j| {
            formatted
                .iter()
                .map(|row| row[j].width())
                .max()
                .unwrap_or(2)
                .max(2)
        })
        .collect();
    let mut widths = vec![2; n];
    let mut budget = available - n * 2;
    while budget > 0 {
        let mut changed = false;
        for (width, wish) in widths.iter_mut().zip(&wishes) {
            if *width < *wish && budget > 0 {
                *width += 1;
                budget -= 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (index, row) in formatted.iter().enumerate() {
        let cells: Vec<_> = row
            .iter()
            .zip(&widths)
            .map(|(r, w)| wrap_cell(r, *w))
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for k in 0..height {
            let mut spans = Vec::new();
            for (j, cell) in cells.iter().enumerate() {
                if j > 0 {
                    push(&mut spans, " │ ", MUTED);
                }
                let w = cell.get(k).map_or(0, |line| line.0);
                let pad = widths[j].saturating_sub(w);
                let left = match alignments[j] {
                    Align::Left => 0,
                    Align::Center => pad / 2,
                    Align::Right => pad,
                };
                push(&mut spans, &" ".repeat(left), Style::default());
                if let Some(line) = cell.get(k) {
                    spans.extend(line.1.clone());
                }
                push(&mut spans, &" ".repeat(pad - left), Style::default());
            }
            out.push(Line::from(spans));
        }
        if index == 0 {
            out.push(Line::styled(
                widths
                    .iter()
                    .map(|w| "─".repeat(*w))
                    .collect::<Vec<_>>()
                    .join("─┼─"),
                MUTED,
            ));
        }
    }
}

/// Whether a character could make shown text differ from what it is: control
/// characters, format characters (zero-width, bidirectional overrides,
/// joiners), variation selectors, tags, and spaces other than U+0020.
pub(crate) fn hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(
            u32::from(c),
            0x00A0
                | 0x00AD
                | 0x034F
                | 0x061C
                | 0x115F
                | 0x1160
                | 0x17B4
                | 0x17B5
                | 0x180B..=0x180F
                | 0x2000..=0x200F
                | 0x2028..=0x202F
                | 0x205F..=0x206F
                | 0x3000
                | 0x3164
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xFFF0..=0xFFFB
                | 0x1D173..=0x1D17A
                | 0xE0000..=0xE0FFF
        )
}

/// The text with every hidden character written as `⟨U+XXXX⟩`.
pub(crate) fn reveal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if hidden(c) {
            out.push_str(&format!("⟨U+{:04X}⟩", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// Text shown exactly as it is, line by line: no Markdown, hidden characters
/// revealed, tabs as four spaces. For what an approval is about.
pub(crate) fn verbatim(text: &str, style: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|line| Line::styled(reveal(line).replace('\t', "    "), style))
        .collect()
}

/// `verbatim`, with the links in it drawn as `links` says: bare URLs, and
/// Markdown links with their brackets still shown as written. A URL with a
/// hidden character in it is no link.
pub(crate) fn verbatim_links(text: &str, style: Style, links: &mut Links) -> Vec<Line<'static>> {
    let shown = |s: &str| reveal(s).replace('\t', "    ");
    text.split('\n')
        .map(|line| {
            let mut spans = Vec::new();
            let mut plain = 0;
            let mut at = 0;
            while at < line.len() {
                let rest = &line[at..];
                let word = line[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
                let found = if rest.starts_with('[') {
                    link(rest).and_then(|(end, _, url)| {
                        let opens = BARE_SCHEMES.iter().any(|p| url.starts_with(p));
                        let from = rest[..end].find(&format!("]({url}"))? + 2;
                        (opens && !url.chars().any(hidden)).then_some((end, from, url))
                    })
                } else if word {
                    None
                } else {
                    bare_url(rest).map(|end| (end, 0, &rest[..end]))
                };
                let Some((end, from, url)) = found else {
                    at += rest.chars().next().map_or(1, char::len_utf8);
                    continue;
                };
                let (label, target) = links.styles(url, style);
                for (part, style) in [
                    (&line[plain..at], style),
                    (&rest[..from], label),
                    (url, target),
                    (&rest[from + url.len()..end], label),
                ] {
                    if !part.is_empty() {
                        spans.push(Span::styled(shown(part), style));
                    }
                }
                at += end;
                plain = at;
            }
            if plain < line.len() {
                spans.push(Span::styled(shown(&line[plain..]), style));
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_links_only_colour_what_verbatim_shows() {
        let source = "見て [題](https://example.invalid/a_(b) \"t\")、(https://example.invalid/c).\n\
                      [相対](a.md) \thttps://example.invalid/d\u{200B}e [x](https://example.invalid/\u{202E}f)\n\n";
        let plain: Vec<String> = verbatim(source, Style::new()).iter().map(text).collect();
        let drawn = verbatim_links(source, Style::new(), &mut Links::default());
        assert_eq!(drawn.iter().map(text).collect::<Vec<_>>(), plain);
        let mut links = Links::tagging();
        let tagged = verbatim_links(source, Style::new(), &mut links);
        assert_eq!(tagged.iter().map(text).collect::<Vec<_>>(), plain);
        let found: Vec<(String, Target)> = tagged
            .iter()
            .flat_map(|l| &l.spans)
            .filter_map(|s| Some((s.content.to_string(), links.target(s.style.fg?)?.clone())))
            .collect();
        let link = |url: &str| Target::Link(url.to_owned());
        let first = "https://example.invalid/a_(b)";
        assert_eq!(
            found,
            [
                ("[題](".to_owned(), link(first)),
                (first.to_owned(), link(first)),
                (" \"t\")".to_owned(), link(first)),
                (
                    "https://example.invalid/c".to_owned(),
                    link("https://example.invalid/c")
                ),
                // Only what is in sight before a hidden character opens.
                (
                    "https://example.invalid/d".to_owned(),
                    link("https://example.invalid/d")
                ),
                (
                    "https://example.invalid/".to_owned(),
                    link("https://example.invalid/")
                ),
            ]
        );
    }

    #[test]
    fn verbatim_keeps_markdown_and_reveals_hidden_characters() {
        let lines = verbatim("```\n**a**\u{200B}b\u{202E}c\u{3000}\n```", Style::new());
        let shown: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(shown, ["```", "**a**⟨U+200B⟩b⟨U+202E⟩c⟨U+3000⟩", "```"]);
        assert_eq!(
            reveal("a\u{7}\u{FE0F}\u{E0041}"),
            "a⟨U+0007⟩⟨U+FE0F⟩⟨U+E0041⟩"
        );
        assert_eq!(reveal("日本語 ok\tx"), "日本語 ok\tx");
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn bare_urls_are_links_without_their_trailing_punctuation() {
        let mut links = Links::tagging();
        let lines = markdown_links(
            "見て https://example.invalid/a_(b)). と file:///tmp/x.md、xhttps://no と http://",
            80,
            &mut links,
        );
        assert_eq!(
            text(&lines[0]),
            "見て https://example.invalid/a_(b)). と file:///tmp/x.md、xhttps://no と http://"
        );
        let tagged: Vec<_> = lines[0]
            .spans
            .iter()
            .filter_map(|s| match links.target(s.style.fg?)? {
                Target::Link(url) => Some((url.as_str(), s.content.as_ref())),
                Target::Code(_) => None,
            })
            .collect();
        assert_eq!(
            tagged,
            [
                (
                    "https://example.invalid/a_(b)",
                    "https://example.invalid/a_(b)"
                ),
                ("file:///tmp/x.md", "file:///tmp/x.md"),
            ]
        );
        // Drawn plainly, links are accented and nothing is tagged.
        let plain = markdown("<https://example.invalid/>", 80);
        assert_eq!(plain[0].spans[0].style, ACCENT);
    }

    #[test]
    fn fence_protects_markdown_and_multiple_links_show_destinations() {
        let input = "# 手順\n- [ ] [検索](https://example.invalid/a_(b) \"タイトル\") と <https://example.invalid/b>\n\n~~~sh\n# コメント\n[not a link](file:///tmp/x)\n~~~\n\u{1b}完了";
        let lines = markdown(input, 80);
        assert_eq!(text(&lines[0]), "手順");
        assert_eq!(lines[0].spans[0].style, HEADING);
        assert_eq!(
            text(&lines[1]),
            "□ 検索 (https://example.invalid/a_(b)) と https://example.invalid/b"
        );
        assert_eq!(text(&lines[4]), "# コメント");
        assert_eq!(lines[4].style, CODE);
        assert_eq!(text(&lines[5]), "[not a link](file:///tmp/x)");
        assert_eq!(text(&lines[6]), "完了");
    }

    #[test]
    fn tagging_names_inline_code_and_whole_code_blocks() {
        let input = "run `cargo test --locked` now\n\n```sh\ngit fetch\n\tgit merge origin/main\n```\n\n    make\n    make install\nafter";
        let mut links = Links::tagging();
        let lines = markdown_links(input, 80, &mut links);
        let code = |line: &Line<'_>| -> Vec<Target> {
            line.spans
                .iter()
                .filter_map(|s| links.target(s.style.fg.or(line.style.fg)?).cloned())
                .collect()
        };
        assert_eq!(
            code(&lines[0]),
            [Target::Code("cargo test --locked".into())]
        );
        assert_eq!(text(&lines[4]), "    git merge origin/main");
        let block = Target::Code("git fetch\n\tgit merge origin/main".into());
        assert_eq!(code(&lines[3]), std::slice::from_ref(&block));
        assert_eq!(code(&lines[4]), [block]);
        let indented = Target::Code("make\nmake install".into());
        assert_eq!(code(&lines[6]), std::slice::from_ref(&indented));
        assert_eq!(code(&lines[7]), [indented]);
        assert_eq!(text(&lines[8]), "after");
        assert!(code(&lines[8]).is_empty());
        // Drawn plainly, code is green as before.
        let plain = markdown(input, 80);
        assert_eq!(plain[0].spans[1].style, CODE);
        assert_eq!(plain[3].style, CODE);
    }

    #[test]
    fn table_tracks_japanese_display_columns_with_wrapping_and_escaped_pipes() {
        let input = "| 項目 | 説明 |\n| --- | ---: |\n| 水 | 東京と大阪 |\n| 大きな机 | a\\|b |";
        let lines = markdown(input, 17);
        let border = lines
            .iter()
            .filter_map(|line| {
                let s = text(line);
                let (before, _) = s.split_once('│')?;
                Some(Span::raw(before).width())
            })
            .collect::<Vec<_>>();
        assert!(border.len() >= 3);
        assert!(border.iter().all(|&column| column == border[0]));
        assert!(lines.iter().all(|line| line.width() <= 17));
        assert!(lines.iter().any(|l| text(l).ends_with("a|b")));
        let narrow = markdown(input, 5);
        assert!(narrow.iter().any(|l| text(l) == "項目: 水"));
        assert!(!narrow.iter().any(|l| text(l).contains('│')));
    }
    #[test]
    fn boxed_paragraph_does_not_wrap_or_shift_the_japanese_table_separator() {
        use ratatui::{
            buffer::Buffer,
            layout::Rect,
            widgets::{Block, Paragraph, Widget, Wrap},
        };
        let area = Rect::new(0, 0, 19, 8);
        let lines = markdown(
            "項目 | 説明\n--- | ---\n水 | あいうえおかきく\nかきく | 低い机",
            17,
        );
        let expected: Vec<u16> = lines
            .iter()
            .filter_map(|line| {
                text(line)
                    .split_once('│')
                    .map(|(left, _)| Span::raw(left).width() as u16 + 1)
            })
            .collect();
        let mut buffer = Buffer::empty(area);
        Paragraph::new(lines)
            .block(Block::bordered())
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);
        let painted: Vec<_> = (1..area.height - 1)
            .filter_map(|y| (1..area.width - 1).find(|&x| buffer[(x, y)].symbol() == "│"))
            .collect();
        assert_eq!(painted, expected);
        assert!(painted.len() >= 3);
    }

    #[test]
    fn conversation_marks_each_writer_with_a_bar_and_the_user_with_a_background() {
        use ratatui::{
            buffer::Buffer,
            layout::Rect,
            widgets::{Block, Paragraph, Widget, Wrap},
        };
        let turns = [
            Turn {
                user: true,
                label: "自分（未送信）",
                body: "あいうえおかきくけこさしすせそ",
            },
            Turn {
                user: false,
                label: "エージェント",
                body: "- 一つ目\n\n済み",
            },
        ];
        let lines = conversation(&turns, 16, &mut Links::default());
        let rows: Vec<_> = lines.iter().map(text).collect();
        assert_eq!(
            rows,
            [
                "▌ 自分（未送信）",
                "▌ あいうえおかき",
                "▌ くけこさしすせ",
                "▌ そ            ",
                "",
                "│ エージェント",
                "│ • 一つ目",
                "│ ",
                "│ 済み",
            ]
        );
        // The paragraph adds no wrap of its own, so every row keeps its bar and
        // the user's background reaches the right border.
        let area = Rect::new(0, 0, 18, 11);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(lines)
            .block(Block::bordered())
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);
        for y in 1..5 {
            assert_eq!(buffer[(1, y)].symbol(), "▌");
            // The terminal paints a wide character's background over both of
            // its cells, so only the cells that start a character count.
            let mut x = 1;
            while x < 17 {
                assert_eq!(buffer[(x, y)].bg, USER_BG, "row {y} column {x}");
                x += Span::raw(buffer[(x, y)].symbol()).width().max(1) as u16;
            }
            assert_eq!(x, 17, "row {y}");
        }
        assert_eq!(buffer[(1, 5)].symbol(), " ");
        for y in 6..10 {
            assert_eq!(buffer[(1, y)].symbol(), "│");
            assert!((1..17).all(|x| buffer[(x, y)].bg != USER_BG), "row {y}");
        }
    }
}
