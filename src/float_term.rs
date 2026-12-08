//! The floating terminal: the user's shell in a frame over the desk, opened
//! for a moment and closed again.
//!
//! A command an agent wrote only ever reaches the shell's input line; the
//! user's Enter runs it. It goes in as a bracketed paste, and only once the
//! shell is known to take one (see `Terminal::takes_paste`), so a newline in
//! it cannot run the lines before it. When that cannot be known, or the code
//! holds characters that do not show, it is copied instead.

use std::{
    env,
    ffi::OsString,
    io,
    num::NonZeroU16,
    process::Command,
    time::{Duration, Instant},
};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier},
    text::Line,
    widgets::Block,
};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::{
    BASE, BG, Desk, FOCUS, Mode, TEXT, WHEEL_ROWS, clear_popup, popup_rect_sized, pty::Pty, render,
};

/// Rows kept above the screen.
const SCROLLBACK: usize = 5000;
/// How long a command waits for the shell's input line.
const PASTE_WAIT: Duration = Duration::from_secs(8);
/// The longest one look at the output takes, so keys still get through
/// while a program floods the terminal.
const PUMP: Duration = Duration::from_millis(12);
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

pub(crate) struct Terminal {
    pty: Pty,
    screen: vt100::Parser<Replies>,
    /// Where the last frame drew the screen, inside the border.
    inner: Rect,
    /// A command on its way to the input line, until when to wait for it.
    pending: Option<(String, Instant)>,
    /// What still runs, asked about before closing.
    closing: Option<Vec<String>>,
    /// Something to say in the frame, until the next key.
    note: String,
    /// A drag over the screen: where it began and where it is, as (row,
    /// column); and whether it went anywhere.
    drag: Option<((u16, u16), (u16, u16))>,
}

impl Terminal {
    fn open(shell: Command, area: Rect, command: Option<String>) -> io::Result<Self> {
        let inner = Block::bordered().inner(frame_rect(area));
        let (rows, cols) = size(inner);
        Ok(Terminal {
            pty: Pty::spawn(shell, rows.get(), cols.get())?,
            screen: vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, Replies::default()),
            inner,
            pending: command.map(|c| (c, Instant::now() + PASTE_WAIT)),
            closing: None,
            note: String::new(),
            drag: None,
        })
    }

    /// Takes in the output so far and answers the questions in it. True if
    /// there was any.
    fn pump(&mut self) -> bool {
        let start = Instant::now();
        let mut any = false;
        while start.elapsed() < PUMP
            && let Some(bytes) = self.pty.read()
        {
            self.screen.process(&bytes);
            any = true;
        }
        if any {
            self.drag = None;
            let replies = std::mem::take(&mut self.screen.callbacks_mut().0);
            if !replies.is_empty() {
                self.pty.write(replies);
            }
        }
        any
    }

    /// Whether the shell's own input line would take a bracketed paste now:
    /// the shell asked for them, its line editor reads the keys, and no
    /// other program (a tmux the shell became, say) has the screen.
    fn takes_paste(&self) -> bool {
        let screen = self.screen.screen();
        screen.bracketed_paste() && !screen.alternate_screen() && self.pty.editing_line()
    }

    /// A paste by the user, to whatever runs in the terminal.
    fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        // No control character, so none that ends the paste early.
        let text: String = text
            .chars()
            .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        self.screen.screen_mut().set_scrollback(0);
        if self.screen.screen().bracketed_paste() {
            self.pty
                .write(format!("{PASTE_START}{text}{PASTE_END}").into_bytes());
            return;
        }
        let text = text.trim_end_matches('\n').replace('\t', " ");
        if text.contains('\n') {
            self.note = "貼り付けを止めました: 改行でそのまま実行されます".into();
        } else {
            self.pty.write(text.into_bytes());
        }
    }

    fn scroll(&mut self, up: bool, rows: u16) {
        let screen = self.screen.screen_mut();
        let (at, rows) = (screen.scrollback(), usize::from(rows));
        screen.set_scrollback(if up {
            at.saturating_add(rows)
        } else {
            at.saturating_sub(rows)
        });
        self.drag = None;
    }

    /// The cell of the screen at `at`, or the nearest one.
    fn cell_at(&self, at: Position) -> (u16, u16) {
        let last = |from: u16, len: u16| from + len.saturating_sub(1);
        (
            at.y.clamp(self.inner.y, last(self.inner.y, self.inner.height)) - self.inner.y,
            at.x.clamp(self.inner.x, last(self.inner.x, self.inner.width)) - self.inner.x,
        )
    }

    /// Text a finished drag went over.
    fn mouse(&mut self, event: MouseEvent) -> Option<String> {
        let at = Position::new(event.column, event.row);
        let inside = self.inner.contains(at);
        let cell = self.cell_at(at);
        let screen = self.screen.screen();
        // A program that asked for the mouse gets it.
        if screen.mouse_protocol_mode() != MouseProtocolMode::None {
            if inside
                && let Some(bytes) = encode_mouse(
                    event,
                    cell,
                    screen.mouse_protocol_mode(),
                    screen.mouse_protocol_encoding(),
                )
            {
                self.pty.write(bytes);
            }
            return None;
        }
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if inside => {
                let up = event.kind == MouseEventKind::ScrollUp;
                if screen.alternate_screen() {
                    // A pager without the mouse scrolls by its arrow keys.
                    let key = KeyEvent::from(if up { KeyCode::Up } else { KeyCode::Down });
                    let keys = encode_key(key, screen.application_cursor());
                    self.pty.write(keys.repeat(usize::from(WHEEL_ROWS)));
                } else {
                    self.scroll(up, WHEEL_ROWS);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => self.drag = inside.then_some((cell, cell)),
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some((_, head)) = &mut self.drag {
                    *head = cell;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let (anchor, head) = self.drag?;
                if anchor == head {
                    self.drag = None;
                    return None;
                }
                let (from, to) = (anchor.min(head), anchor.max(head));
                let text = screen.contents_between(from.0, from.1, to.0, to.1 + 1);
                let lines: Vec<_> = text.lines().map(str::trim_end).collect();
                return Some(lines.join("\n"));
            }
            _ => {}
        }
        None
    }

    fn draw(&mut self, f: &mut Frame) -> Rect {
        let rect = frame_rect(f.area());
        let inner = Block::bordered().inner(rect);
        let (rows, cols) = size(inner);
        if self.screen.screen().size() != (rows, cols) {
            self.screen.set_size(rows, cols);
            self.pty.resize(rows.get(), cols.get());
            self.drag = None;
        }
        self.inner = inner;
        let screen = self.screen.screen();
        let back = screen.scrollback();
        let (footer, warn) = if let Some(jobs) = &self.closing {
            let jobs = shorten(&jobs.join(", "), 24);
            (
                format!(" 動いています: {jobs}  Ctrl+Q / y: 止めて閉じる  他: 戻る "),
                true,
            )
        } else if self.pending.is_some() {
            (" コマンドを入力欄に入れています… ".into(), false)
        } else if !self.note.is_empty() {
            (format!(" {} ", self.note), true)
        } else if back > 0 {
            (
                format!(" ↑ {back} 行前  Shift+PgDn・ホイール: 戻る "),
                false,
            )
        } else {
            (" Ctrl+Q: 閉じる  Shift+PgUp: 前の出力 ".into(), false)
        };
        let footer = if warn {
            Line::styled(footer, BASE.fg(BG).bg(Color::Rgb(247, 118, 142)))
        } else {
            Line::from(footer)
        };
        clear_popup(f, rect);
        f.render_widget(
            Block::bordered()
                .style(BASE)
                .border_style(FOCUS)
                .title(" 端末 ")
                .title_bottom(footer),
            rect,
        );
        let selected = self
            .drag
            .filter(|(anchor, head)| anchor != head)
            .map(|(anchor, head)| anchor.min(head)..=anchor.max(head));
        let buffer = f.buffer_mut();
        for row in 0..inner.height {
            for col in 0..inner.width {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                let mut style = BASE
                    .fg(color(cell.fgcolor(), TEXT))
                    .bg(color(cell.bgcolor(), BG));
                for (on, modifier) in [
                    (cell.bold(), Modifier::BOLD),
                    (cell.dim(), Modifier::DIM),
                    (cell.italic(), Modifier::ITALIC),
                    (cell.underline(), Modifier::UNDERLINED),
                    (
                        cell.inverse()
                            != selected.as_ref().is_some_and(|s| s.contains(&(row, col))),
                        Modifier::REVERSED,
                    ),
                ] {
                    if on {
                        style = style.add_modifier(modifier);
                    }
                }
                // A cell as wide as ratatui takes it to be, or the rest of
                // the row (and the border) would shift. The cell after a
                // wide one stays blank.
                let text = cell.contents();
                let width = 1 + u16::from(cell.is_wide());
                let fits = unicode_width::UnicodeWidthStr::width(text) == usize::from(width)
                    && col + width <= inner.width;
                let target = &mut buffer[(inner.x + col, inner.y + row)];
                target.set_symbol(if fits { text } else { " " });
                target.set_style(style);
            }
        }
        // The cursor also places what an IME is composing.
        let (row, col) = screen.cursor_position();
        if !screen.hide_cursor() && back == 0 && self.closing.is_none() {
            f.set_cursor_position((
                inner.x + col.min(cols.get() - 1),
                inner.y + row.min(rows.get() - 1),
            ));
        }
        rect
    }
}

fn frame_rect(area: Rect) -> Rect {
    let part = |n: u16, tenths: u32| (u32::from(n) * tenths / 10) as u16;
    popup_rect_sized(area, part(area.width, 9), part(area.height, 8))
}

fn size(inner: Rect) -> (NonZeroU16, NonZeroU16) {
    let at_least_one = |n| NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN);
    (at_least_one(inner.height), at_least_one(inner.width))
}

fn color(color: vt100::Color, default: Color) -> Color {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn shorten(text: &str, chars: usize) -> String {
    let mut short: String = text.chars().take(chars).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// The user's shell, told what the screen understands rather than about the
/// terminal lazygtd itself runs in.
fn user_shell() -> Command {
    let shell = env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OsString::from("/bin/sh"));
    let mut command = Command::new(shell);
    command
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        // ncurses draws boxes in Unicode, not in a switched charset.
        .env("NCURSES_NO_UTF8_ACS", "1");
    for name in ["TERM_PROGRAM", "TERM_PROGRAM_VERSION", "LINES", "COLUMNS"] {
        command.env_remove(name);
    }
    command
}

/// Answers to what programs ask a terminal, to write back to them. fish
/// waits for its first answer before it shows a prompt.
#[derive(Default)]
struct Replies(Vec<u8>);

impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        let reply = match (i1, c, first) {
            (None, 'c', 0) => "\x1b[?62;22c".to_owned(),
            (Some(b'>'), 'c', 0) => "\x1b[>0;0;0c".to_owned(),
            (None, 'n', 5) => "\x1b[0n".to_owned(),
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                let cols = screen.size().1.get();
                format!("\x1b[{};{}R", row + 1, col.min(cols - 1) + 1)
            }
            _ => return,
        };
        self.0.extend(reply.into_bytes());
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let (code, color) = match params {
            [b"10", b"?"] => (10, TEXT),
            [b"11", b"?"] => (11, BG),
            _ => return,
        };
        if let Color::Rgb(r, g, b) = color {
            let reply =
                format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\");
            self.0.extend(reply.into_bytes());
        }
    }
}

/// xterm's modifier parameter; 1 is none.
fn modifier_code(modifiers: KeyModifiers) -> u8 {
    1 + u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 4 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
}

/// The bytes a terminal sends for a key; none for keys it has no bytes for.
fn encode_key(key: KeyEvent, application_cursor: bool) -> Vec<u8> {
    let code = modifier_code(key.modifiers);
    let letter = |c: char, application: bool| match (code, application) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{code}{c}"),
    };
    let tilde = |n: u8| match code {
        1 => format!("\x1b[{n}~"),
        _ => format!("\x1b[{n};{code}~"),
    };
    let text = match key.code {
        KeyCode::Up => letter('A', application_cursor),
        KeyCode::Down => letter('B', application_cursor),
        KeyCode::Right => letter('C', application_cursor),
        KeyCode::Left => letter('D', application_cursor),
        KeyCode::Home => letter('H', application_cursor),
        KeyCode::End => letter('F', application_cursor),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => letter(char::from(b'O' + n), true),
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        KeyCode::BackTab => "\x1b[Z".into(),
        code => {
            let c = match code {
                KeyCode::Enter => '\r',
                KeyCode::Tab => '\t',
                KeyCode::Esc => '\x1b',
                KeyCode::Backspace if key.modifiers.contains(KeyModifiers::CONTROL) => '\x08',
                KeyCode::Backspace => '\x7f',
                KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => match c {
                    'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' | '^' | '_' => {
                        char::from(c as u8 & 0x1f)
                    }
                    ' ' | '@' | '2' => '\0',
                    // crossterm reads the bytes 0x1c to 0x1f as Ctrl+4 to 7.
                    '4'..='7' => char::from(c as u8 - b'4' + 0x1c),
                    '/' => '\x1f',
                    '?' | '8' => '\x7f',
                    c => c,
                },
                KeyCode::Char(c) => c,
                _ => return Vec::new(),
            };
            let alt = if key.modifiers.contains(KeyModifiers::ALT) {
                "\x1b"
            } else {
                ""
            };
            format!("{alt}{c}")
        }
    };
    text.into_bytes()
}

/// A mouse event at `(row, col)` of the screen as the program asked for it.
fn encode_mouse(
    event: MouseEvent,
    (row, col): (u16, u16),
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let button = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let moves = matches!(
        mode,
        MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion
    );
    let (code, release) = match event.kind {
        MouseEventKind::Down(b) => (button(b), false),
        MouseEventKind::Up(b) if mode != MouseProtocolMode::Press => (button(b), true),
        MouseEventKind::Drag(b) if moves => (button(b) + 32, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        _ => return None,
    };
    let code = code + 4 * (modifier_code(event.modifiers) - 1);
    let (x, y) = (col + 1, row + 1);
    if encoding == MouseProtocolEncoding::Sgr {
        let end = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes());
    }
    // The old form has one byte each, and no button on release.
    let code = if release { code | 3 } else { code };
    let byte = |n: u16| u8::try_from(n + 32).ok().filter(u8::is_ascii);
    Some(vec![0x1b, b'[', b'M', code + 32, byte(x)?, byte(y)?])
}

/// `code` as it may go into the shell's input line, or why it may not.
fn pasteable(code: &str) -> Result<String, &'static str> {
    let code = code.replace("\r\n", "\n");
    let code = code.trim_matches('\n').trim_end();
    if code.is_empty() {
        Err("コードが空です")
    } else if code.chars().any(render::hidden) {
        Err("見えない文字か制御文字が入っています")
    } else {
        Ok(code.to_owned())
    }
}

/// The pieces of code the picker lists around the chosen `row`: the index of
/// the first one and a line for each.
pub(crate) fn command_lines(codes: &[String], row: usize) -> (usize, Vec<String>) {
    let from = row.saturating_sub(5);
    let lines = codes
        .iter()
        .enumerate()
        .skip(from)
        .take(9)
        .map(|(i, code)| {
            let mark = if i == row { ">" } else { " " };
            let count = code.lines().count();
            let more = if count > 1 {
                format!("（{count} 行）")
            } else {
                String::new()
            };
            let first = render::reveal(code.lines().next().unwrap_or_default());
            format!("{mark} {}{more}", shorten(&first.replace('\t', " "), 44))
        })
        .collect();
    (from, lines)
}

impl Desk {
    /// Opens the floating terminal, with `command` on its way to the shell's
    /// input line.
    pub(super) fn open_terminal(&mut self, command: Option<&str>) {
        self.open_shell(user_shell(), command);
    }

    fn open_shell(&mut self, shell: Command, command: Option<&str>) {
        let (command, refused) = match command.map(|code| (code, pasteable(code))) {
            None => (None, None),
            Some((_, Ok(command))) => (Some(command), None),
            Some((code, Err(why))) => (None, Some((code, why))),
        };
        match Terminal::open(shell, self.screen_area, command) {
            Ok(terminal) => {
                self.terminal = Some(terminal);
                self.mode = Mode::Terminal;
                if let Some((code, why)) = refused {
                    self.copy_instead(code, why);
                }
            }
            Err(e) => {
                self.mode = Mode::Desk;
                self.status = format!("端末を開けません: {e}");
            }
        }
    }

    /// `$`: the code in Details, to pick one when there are several.
    pub(super) fn pick_command(&mut self) {
        let codes = self.hits.detail_text.codes();
        match codes.as_slice() {
            [] => self.status = "Details にコードがありません（T で端末だけを開きます）".into(),
            [code] => self.open_terminal(Some(code)),
            _ => self.mode = Mode::Commands(codes, 0),
        }
    }

    fn copy_instead(&mut self, code: &str, why: &str) {
        self.copy(code);
        if let Some(terminal) = &mut self.terminal {
            terminal.note = format!("入力欄に入れず、コピーしました: {why}");
        }
    }

    /// Takes in the terminal's output, puts a waiting command into the
    /// shell's input line once it is safe, and closes after the shell
    /// exits. True if the screen changed.
    pub(super) fn pump_terminal(&mut self, now: Instant) -> bool {
        let Some(terminal) = &mut self.terminal else {
            return false;
        };
        let changed = terminal.pump();
        if terminal.pending.is_some() && terminal.takes_paste() {
            if let Some((command, _)) = terminal.pending.take() {
                terminal.paste(&command);
            }
            return true;
        }
        if !changed && terminal.pty.exited() {
            self.close_terminal();
            return true;
        }
        if let Some((command, _)) = terminal.pending.take_if(|(_, until)| now >= *until) {
            self.copy_instead(&command, "シェルが貼り付けに対応しているか確かめられません");
            return true;
        }
        changed
    }

    /// Ends the shell and what it started, and goes back to the desk.
    fn close_terminal(&mut self) {
        let Some(mut terminal) = self.terminal.take() else {
            return;
        };
        self.mode = Mode::Desk;
        let left = terminal.pty.end();
        self.status = if left.is_empty() {
            "端末を閉じました".into()
        } else {
            format!("端末を閉じましたが、止められません: {}", left.join(", "))
        };
    }

    /// Every key goes to the shell but Ctrl+Q, which closes the terminal,
    /// and Shift+PageUp/PageDown, which read back.
    pub(super) fn terminal_key(&mut self, key: KeyEvent) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = |c| key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char(c);
        if terminal.closing.take().is_some() {
            // A held key repeats; only a new press answers.
            if key.kind == KeyEventKind::Press && (ctrl('q') || key.code == KeyCode::Char('y')) {
                self.close_terminal();
            }
            return;
        }
        if ctrl('q') {
            let jobs = terminal.pty.jobs();
            if jobs.is_empty() {
                self.close_terminal();
            } else {
                terminal.closing = Some(jobs);
            }
            return;
        }
        // An Enter typed too early must not run the command as it arrives.
        if terminal.pending.is_some() && !ctrl('c') {
            return;
        }
        terminal.note.clear();
        if key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let page = terminal.inner.height.saturating_sub(2).max(1);
            terminal.scroll(key.code == KeyCode::PageUp, page);
            return;
        }
        terminal.drag = None;
        let screen = terminal.screen.screen_mut();
        screen.set_scrollback(0);
        let bytes = encode_key(key, screen.application_cursor());
        if !bytes.is_empty() {
            terminal.pty.write(bytes);
        }
    }

    pub(super) fn terminal_paste(&mut self, text: &str) {
        if let Some(terminal) = &mut self.terminal
            && terminal.pending.is_none()
            && terminal.closing.is_none()
        {
            terminal.paste(text);
        }
    }

    pub(super) fn terminal_mouse(&mut self, event: MouseEvent) {
        let Some(text) = self.terminal.as_mut().and_then(|t| t.mouse(event)) else {
            return;
        };
        self.copy(&text);
        if let Some(terminal) = &mut self.terminal {
            terminal.note = shorten(&self.status, 40);
        }
    }

    pub(super) fn draw_terminal(&mut self, f: &mut Frame) {
        if let Some(terminal) = &mut self.terminal {
            self.hits.popup = Some(terminal.draw(f));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_sent_as_a_terminal_sends_them() {
        let send = |code, modifiers| encode_key(KeyEvent::new(code, modifiers), false);
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(send(KeyCode::Char('あ'), none), "あ".as_bytes());
        assert_eq!(send(KeyCode::Char('A'), KeyModifiers::SHIFT), b"A");
        assert_eq!(send(KeyCode::Char('c'), ctrl), b"\x03");
        assert_eq!(send(KeyCode::Char(' '), ctrl), b"\0");
        assert_eq!(send(KeyCode::Char('4'), ctrl), b"\x1c");
        assert_eq!(send(KeyCode::Char('7'), ctrl), b"\x1f");
        assert_eq!(send(KeyCode::Char('b'), KeyModifiers::ALT), b"\x1bb");
        assert_eq!(send(KeyCode::Enter, none), b"\r");
        assert_eq!(send(KeyCode::Backspace, none), b"\x7f");
        assert_eq!(send(KeyCode::Up, none), b"\x1b[A");
        assert_eq!(send(KeyCode::Right, ctrl), b"\x1b[1;5C");
        assert_eq!(send(KeyCode::Delete, none), b"\x1b[3~");
        assert_eq!(send(KeyCode::F(1), none), b"\x1bOP");
        assert_eq!(send(KeyCode::F(5), none), b"\x1b[15~");
        assert_eq!(send(KeyCode::CapsLock, none), b"");
        assert_eq!(encode_key(KeyCode::Up.into(), true), b"\x1bOA");
    }

    #[test]
    fn the_mouse_is_reported_the_way_the_program_asked() {
        let event = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let down = event(MouseEventKind::Down(MouseButton::Left));
        let up = event(MouseEventKind::Up(MouseButton::Left));
        let drag = event(MouseEventKind::Drag(MouseButton::Left));
        let (press, motion) = (
            MouseProtocolMode::PressRelease,
            MouseProtocolMode::ButtonMotion,
        );
        let (sgr, old) = (MouseProtocolEncoding::Sgr, MouseProtocolEncoding::Default);
        let sent = |event, mode, encoding| encode_mouse(event, (4, 9), mode, encoding);
        assert_eq!(sent(down, press, sgr).unwrap(), b"\x1b[<0;10;5M");
        assert_eq!(sent(up, press, sgr).unwrap(), b"\x1b[<0;10;5m");
        assert_eq!(sent(drag, press, sgr), None);
        assert_eq!(sent(drag, motion, sgr).unwrap(), b"\x1b[<32;10;5M");
        assert_eq!(sent(down, press, old).unwrap(), b"\x1b[M *%");
        assert_eq!(sent(up, press, old).unwrap(), b"\x1b[M#*%");
    }

    #[test]
    fn only_code_that_shows_in_full_goes_to_the_input_line() {
        assert_eq!(pasteable("\nls -la\n").unwrap(), "ls -la");
        assert_eq!(pasteable("a\r\n\tb\n").unwrap(), "a\n\tb");
        assert_eq!(pasteable("echo 日本語").unwrap(), "echo 日本語");
        for code in [
            "",
            "\n",
            "ls\x1b[201~\nid",
            "ls\rid",
            "a\u{202e}b",
            "a\u{200b}b",
        ] {
            assert!(pasteable(code).is_err(), "{code:?}");
        }
    }

    #[test]
    fn questions_to_the_terminal_are_answered() {
        let n = |n| NonZeroU16::new(n).unwrap();
        let mut screen = vt100::Parser::new_with_callbacks(n(5), n(20), 0, Replies::default());
        screen.process(b"ab\x1b[6n\x1b[c\x1b]11;?\x07\x1b[?u\x1b[>0q");
        assert_eq!(
            String::from_utf8(screen.callbacks().0.clone()).unwrap(),
            "\x1b[1;3R\x1b[?62;22c\x1b]11;rgb:2424/2828/3b3b\x1b\\"
        );
    }

    #[cfg(unix)]
    mod shell {
        use super::*;
        use crate::tests::press;
        use ratatui::{Terminal as Screen, backend::TestBackend};

        /// A desk with `script` running in the floating terminal.
        fn desk_with(script: &str, command: Option<&str>) -> Desk {
            let mut desk = Desk::demo();
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", script]);
            view(&mut desk, 100, 40);
            desk.open_shell(shell, command);
            assert!(desk.terminal.is_some(), "{}", desk.status);
            desk
        }

        fn view(desk: &mut Desk, width: u16, height: u16) -> String {
            let mut screen = Screen::new(TestBackend::new(width, height)).unwrap();
            screen.draw(|f| desk.draw(f)).unwrap();
            let b = screen.backend().buffer();
            let mut text = String::new();
            for y in 0..height {
                let mut x = 0;
                while x < width {
                    let symbol = b[(x, y)].symbol();
                    text.push_str(symbol);
                    // A wide character covers the blank cell after it.
                    x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
                }
                text.push('\n');
            }
            text
        }

        /// Pumps until `done`, failing after a while.
        fn until(desk: &mut Desk, what: &str, done: impl Fn(&mut Desk) -> bool) {
            let start = Instant::now();
            while !done(desk) {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "{what}: {}",
                    view(desk, 100, 40)
                );
                desk.pump_terminal(Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn shows(text: &str) -> impl Fn(&mut Desk) -> bool {
            move |desk| view(desk, 100, 40).contains(text)
        }

        fn ctrl(desk: &mut Desk, c: char) {
            desk.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        }

        #[test]
        fn the_frame_shows_output_takes_keys_and_closes_with_the_shell() {
            let mut desk = desk_with(
                "printf '\\033[31m日 本 \\033[0m'; stty size; read x; echo \"got $x\"; read y",
                None,
            );
            // 100x40 gives a 90x32 frame, 88x30 inside the border.
            until(&mut desk, "output", shows("30 88"));
            let screen = view(&mut desk, 100, 40);
            assert!(screen.contains("端末") && screen.contains("Ctrl+Q: 閉じる"));
            assert!(screen.contains("日"), "{screen}");
            // q and the box keys are the shell's, not the desk's.
            for c in ['q', '1', 'あ'] {
                assert!(!press(&mut desk, c));
            }
            desk.key(KeyCode::Enter.into());
            until(&mut desk, "typed", shows("got q1"));
            assert!(view(&mut desk, 100, 40).contains('あ'));
            desk.key(KeyCode::Enter.into());
            until(&mut desk, "closed", |desk| desk.terminal.is_none());
            assert_eq!(desk.mode, Mode::Desk);
            assert_eq!(desk.status, "端末を閉じました");
        }

        #[test]
        fn a_resize_reaches_the_shell() {
            let mut desk = desk_with(
                "trap 'stty size' WINCH; echo ready; while :; do sleep 0.05; done",
                None,
            );
            until(&mut desk, "ready", shows("ready"));
            until(&mut desk, "resized", |desk| {
                view(desk, 80, 30).contains("22 70")
            });
            // Too small for the desk: nothing is drawn, nothing breaks.
            view(&mut desk, 20, 5);
        }

        #[test]
        fn closing_asks_about_what_runs_and_leaves_nothing() {
            // A job that ignores SIGHUP, in the background.
            let mut desk = desk_with(
                "nohup sleep 987 >/dev/null 2>&1 & echo \"job $!.\"; read x",
                None,
            );
            until(&mut desk, "started", shows("job "));
            until(&mut desk, "running", |desk| {
                desk.terminal.as_ref().unwrap().pty.jobs() == ["sleep"]
            });
            let screen = view(&mut desk, 100, 40);
            let job = screen.split("job ").nth(1).unwrap();
            let job = job.split('.').next().unwrap().to_owned();
            let alive = || {
                let status = Command::new("kill").args(["-0", &job]).output().unwrap();
                status.status.success()
            };
            ctrl(&mut desk, 'q');
            assert!(view(&mut desk, 100, 40).contains("動いています: sleep"));
            // Any other key goes back, and does not reach the shell.
            desk.key(KeyCode::Enter.into());
            assert!(desk.terminal.is_some() && alive());
            ctrl(&mut desk, 'q');
            ctrl(&mut desk, 'q');
            assert!(desk.terminal.is_none());
            assert_eq!(desk.status, "端末を閉じました");
            let start = Instant::now();
            while alive() {
                assert!(start.elapsed() < Duration::from_secs(5), "{job} is left");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Stands in for a shell's line editor: takes keys one by one and
        /// shows the bytes it got.
        const EDITOR: &str = "stty raw -echo; printf '\\033[?2004hready'; \
            dd bs=1 count=23 2>/dev/null | od -An -c | tr -d ' \\n'; sleep 5";

        #[test]
        fn a_command_arrives_as_one_bracketed_paste_without_an_enter() {
            // Only /bin/sh itself leads; dd runs in its group without job
            // control, as a line editor inside the shell would.
            let mut desk = desk_with(EDITOR, Some("ls -a\nid -u\n"));
            until(&mut desk, "pasted", shows("033[200~ls-a\\nid-u033[201~"));
            assert!(desk.terminal.as_ref().unwrap().pending.is_none());
        }

        #[test]
        fn a_command_is_only_copied_when_a_paste_could_run_it() {
            // No bracketed paste, and the terminal's own line mode.
            let mut desk = desk_with("echo ready; read x; echo \"ran $x\"", Some("id\nid"));
            until(&mut desk, "ready", shows("ready"));
            assert!(shows("コマンドを入力欄に入れています")(
                &mut desk
            ));
            // An early Enter is not passed on.
            desk.key(KeyCode::Enter.into());
            desk.pump_terminal(Instant::now() + PASTE_WAIT);
            assert!(shows("入力欄に入れず、コピーしました")(
                &mut desk
            ));
            // The same when the user pastes several lines there.
            desk.paste("id\nid\n");
            assert!(shows("貼り付けを止めました")(&mut desk));
            desk.paste("one line\n");
            desk.key(KeyCode::Enter.into());
            until(&mut desk, "line", shows("ran one line"));

            // Asking for pastes while in line mode is not enough.
            let mut desk = desk_with("printf '\\033[?2004hready'; read x", Some("id"));
            until(&mut desk, "ready", shows("ready"));
            desk.pump_terminal(Instant::now());
            assert!(desk.terminal.as_ref().unwrap().pending.is_some());

            let mut desk = desk_with("read x", Some("ls\u{200b}"));
            assert!(shows("見えない文字か制御文字")(&mut desk));
            assert!(desk.terminal.as_ref().unwrap().pending.is_none());
        }

        #[test]
        fn output_scrolls_back_and_a_drag_copies_it() {
            let mut desk = desk_with("seq 1 100; printf end; read x", None);
            until(&mut desk, "output", shows("end"));
            assert!(!shows("│50 ")(&mut desk));
            let page = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
            desk.key(page(KeyCode::PageUp));
            assert!(shows("│50 ")(&mut desk));
            assert!(shows("↑ 28 行前")(&mut desk));
            desk.key(page(KeyCode::PageDown));
            assert!(shows("│100 ")(&mut desk));

            let inner = desk.terminal.as_ref().unwrap().inner;
            let mouse = |kind, column, row| MouseEvent {
                kind,
                column: inner.x + column,
                row: inner.y + row,
                modifiers: KeyModifiers::NONE,
            };
            desk.mouse(mouse(MouseEventKind::ScrollUp, 0, 0));
            assert!(shows("↑ 3 行前")(&mut desk));
            desk.mouse(mouse(MouseEventKind::ScrollDown, 0, 0));
            let left = MouseButton::Left;
            desk.mouse(mouse(MouseEventKind::Down(left), 0, 0));
            desk.mouse(mouse(MouseEventKind::Drag(left), 1, 1));
            desk.mouse(mouse(MouseEventKind::Up(left), 1, 1));
            assert!(
                desk.status
                    .starts_with("コピーしました（テスト・2 行）: 72"),
                "{}",
                desk.status
            );
        }

        #[test]
        fn dollar_offers_the_code_in_details() {
            let mut desk = Desk::demo();
            let body = "見る: `git status`\n\n```sh\nmake\nmake test\n```\n\nまた `git status`";
            let item = desk.store.add_with_body("Synthetic", body, "user").unwrap();
            desk.reload().unwrap();
            desk.focus_item(item.id);
            view(&mut desk, 100, 40);
            press(&mut desk, '$');
            let Mode::Commands(codes, 0) = &desk.mode else {
                panic!("{:?}", desk.mode);
            };
            assert_eq!(codes, &["git status", "make\nmake test"]);
            press(&mut desk, 'j');
            let screen = view(&mut desk, 100, 40);
            assert!(screen.contains("> make（2 行）"), "{screen}");
            assert!(desk.terminal.is_none());
            desk.key(KeyCode::Esc.into());
            assert_eq!(desk.mode, Mode::Desk);
        }
    }
}
