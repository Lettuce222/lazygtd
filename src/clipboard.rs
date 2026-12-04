//! Copying text from Details. While the TUI takes the mouse, a drag no longer
//! selects text in the terminal, and Shift+drag selects whole rows of the
//! screen across the boxes. So the TUI copies what was clicked or dragged
//! over in Details itself:
//!
//! - inside tmux, into a tmux buffer (`load-buffer -w` also hands it to the
//!   terminal's clipboard when tmux's `set-clipboard` allows);
//! - into the OS clipboard (`pbcopy`, `wl-copy`, `xclip`, `xsel`);
//! - when neither took it, to the terminal as an OSC 52 escape.

use std::{
    env,
    io::{self, Write},
    process::{Command, Stdio},
};

/// Copies `text`, and says where it went.
pub(crate) fn copy(text: &str) -> Result<&'static str, String> {
    let tmux = env::var_os("TMUX").is_some()
        && (pipe("tmux", &["load-buffer", "-w", "-"], text).is_ok()
            || pipe("tmux", &["load-buffer", "-"], text).is_ok());
    let system = system_tools()
        .iter()
        .any(|(program, args)| pipe(program, args, text).is_ok());
    match (system, tmux) {
        (true, true) => Ok("クリップボードと tmux のバッファ"),
        (true, false) => Ok("クリップボード"),
        (false, true) => Ok("tmux のバッファ"),
        (false, false) => {
            let mut out = io::stdout();
            out.write_all(osc52(text).as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| e.to_string())?;
            Ok("端末のクリップボード（OSC 52）")
        }
    }
}

/// The OS clipboard commands to try, in order; the first that works wins.
fn system_tools() -> Vec<(&'static str, &'static [&'static str])> {
    if cfg!(target_os = "macos") {
        return vec![("pbcopy", &[])];
    }
    if cfg!(windows) {
        // clip.exe garbles UTF-8; the terminal's OSC 52 does better.
        return Vec::new();
    }
    let mut tools: Vec<(&str, &[&str])> = Vec::new();
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        tools.push(("wl-copy", &[]));
    }
    if env::var_os("DISPLAY").is_some() {
        tools.push(("xclip", &["-selection", "clipboard"]));
        tools.push(("xsel", &["--clipboard", "--input"]));
    }
    tools
}

/// Runs `program` with `text` on its standard input.
fn pipe(program: &str, args: &[&str], text: &str) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .expect("piped")
        .write_all(text.as_bytes());
    let status = child.wait()?;
    written?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{program} exited with {status}")))
    }
}

/// The escape that asks the terminal to put `text` on its clipboard.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_carries_the_text_in_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("ls -la 日本".as_bytes()), "bHMgLWxhIOaXpeacrA==");
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }
}
