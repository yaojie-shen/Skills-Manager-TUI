//! Raw Markdown with a grapheme cursor. Visual rows point into the original
//! UTF-8 buffer. Neither soft wraps nor terminal decorations enter a copy.
use super::{
    app::{Ctx, Hints},
    widgets::PopupSurface,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::event::{KeyCode, KeyEvent, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use skills::util::display_safe;
use std::{
    fs,
    io::Write,
    ops::Range,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::{Command, Stdio},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub struct Reader {
    path: PathBuf,
    raw: String,
    offsets: Vec<usize>,
    rows: Vec<usize>,
    width: usize,
    height: usize,
    top: usize,
    cursor: usize,
    anchor: Option<usize>,
    status: String,
    read_error: String,
    failed_copy: Option<String>,
}

impl Reader {
    pub fn open(path: PathBuf) -> Self {
        let (raw, status) = match fs::read_to_string(&path) {
            Ok(text) => (text, String::new()),
            Err(e) => (String::new(), format!("Cannot read file: {e}")),
        };
        let offsets = raw
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .chain([raw.len()])
            .collect();
        Self {
            path,
            raw,
            offsets,
            rows: vec![0],
            width: 0,
            height: 1,
            top: 0,
            cursor: 0,
            anchor: None,
            read_error: status,
            status: String::new(),
            failed_copy: None,
        }
    }

    pub fn hints() -> Hints {
        &[
            ("y", "copy selection/all"),
            ("Y", "copy all"),
            ("p", "copy path"),
            ("v", "mark"),
            ("arrows", "move"),
            ("o", "OSC 52"),
            ("s", "save"),
            ("Esc", "back"),
        ]
    }

    fn grapheme(&self, i: usize) -> &str {
        &self.raw[self.offsets[i]..self.offsets[i + 1]]
    }

    fn wrap(&mut self, width: usize) {
        if width == self.width {
            return;
        }
        self.width = width;
        self.rows = vec![0];
        let mut column = 0;
        for i in 0..self.offsets.len() - 1 {
            let s = self.grapheme(i);
            if s.ends_with('\n') {
                self.rows.push(i + 1);
                column = 0;
                continue;
            }
            let n = if s == "\t" { 4 } else { s.width() };
            if column > 0 && column + n > width {
                self.rows.push(i);
                column = 0;
            }
            column += n;
        }
    }

    fn row(&self) -> usize {
        self.rows
            .partition_point(|&start| start <= self.cursor)
            .saturating_sub(1)
    }

    fn move_by(&mut self, delta: isize) {
        let row = self.row();
        let new = row.saturating_add_signed(delta).min(self.rows.len() - 1);
        let end = self
            .rows
            .get(new + 1)
            .copied()
            .unwrap_or(self.offsets.len())
            .saturating_sub(1);
        self.cursor = (self.rows[new] + self.cursor - self.rows[row]).min(end);
    }

    fn selection(&self) -> Option<Range<usize>> {
        self.anchor
            .map(|a| a.min(self.cursor)..(a.max(self.cursor) + 1).min(self.offsets.len() - 1))
    }

    fn text(&self) -> &str {
        match self.selection() {
            Some(range) => &self.raw[self.offsets[range.start]..self.offsets[range.end]],
            None => &self.raw,
        }
    }

    pub fn mouse(&mut self, m: MouseEvent) {
        match m.kind {
            MouseEventKind::ScrollUp => self.move_by(-3),
            MouseEventKind::ScrollDown => self.move_by(3),
            _ => {}
        }
    }

    /// Return true to pop just this reader, leaving the underlying list intact.
    pub fn key(&mut self, k: KeyEvent) -> bool {
        if !matches!(k.code, KeyCode::Char('s' | 'o')) {
            self.failed_copy = None;
            self.status.clear();
        }
        match k.code {
            KeyCode::Esc if self.anchor.is_some() => self.anchor = None,
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Left | KeyCode::Char('h') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => {
                self.cursor = (self.cursor + 1).min(self.offsets.len() - 1)
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::PageUp => self.move_by(-(self.height as isize)),
            KeyCode::PageDown | KeyCode::Char(' ') => self.move_by(self.height as isize),
            KeyCode::Home | KeyCode::Char('g') => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = self.offsets.len() - 1,
            KeyCode::Char('v') => {
                self.anchor = if self.anchor.is_none() {
                    Some(self.cursor)
                } else {
                    None
                }
            }
            KeyCode::Char(c @ ('y' | 'Y' | 'p' | 's' | 'o')) => {
                let text = match c {
                    'p' => self.path.display().to_string(),
                    'Y' => self.raw.clone(),
                    's' | 'o' => self
                        .failed_copy
                        .clone()
                        .unwrap_or_else(|| self.text().into()),
                    _ => self.text().into(),
                };
                self.status = match transfer(c, &text) {
                    Ok(message) => message,
                    Err(error) => {
                        self.failed_copy = Some(text);
                        format!("{error}. s save · o OSC 52")
                    }
                };
            }
            _ => {}
        }
        false
    }

    pub fn draw(&mut self, f: &mut Frame, rect: Rect, ctx: &Ctx) {
        let th = &ctx.settings.theme;
        f.render_widget(PopupSurface, rect);
        let block = th.block(
            format!(" Raw · {} ", display_safe(&self.path.to_string_lossy())),
            true,
        );
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        if inner.is_empty() {
            return;
        }
        self.height = inner.height.saturating_sub(2).max(1) as usize;
        self.wrap(inner.width as usize);
        let row = self.row();
        self.top = self.top.min(row).max((row + 1).saturating_sub(self.height));
        let selected = self.selection();
        let mut lines = vec![];
        for r in self.top..(self.top + self.height).min(self.rows.len()) {
            let end = self
                .rows
                .get(r + 1)
                .copied()
                .unwrap_or(self.offsets.len() - 1);
            let mut spans = vec![];
            for i in self.rows[r]..end {
                let style = if i == self.cursor {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else if selected.as_ref().is_some_and(|s| s.contains(&i)) {
                    th.selected()
                } else {
                    Style::default()
                };
                let s = self.grapheme(i);
                let text = if s.ends_with('\n') {
                    " "
                } else if s == "\t" {
                    "    "
                } else {
                    s
                };
                spans.push(Span::styled(display_safe(text), style));
            }
            if self.cursor == end && r == row {
                spans.push(Span::styled(" ", th.selected()));
            }
            lines.push(Line::from(spans));
        }
        f.render_widget(Paragraph::new(lines), inner);
        if inner.height >= 3 {
            let line = Rect::new(inner.x, inner.bottom() - 2, inner.width, 1);
            let mark = if selected.is_some() { "MARK · " } else { "" };
            let info = if self.status.is_empty() && !self.read_error.is_empty() {
                self.read_error.clone()
            } else if self.status.is_empty() {
                format!(
                    "{mark}{}/{} · v mark · y copy · Y all · p path",
                    row + 1,
                    self.rows.len()
                )
            } else {
                self.status.clone()
            };
            f.render_widget(Paragraph::new(info).style(th.accent()), line);
            f.render_widget(
                Paragraph::new("o OSC 52 · s save · Esc back").style(th.dim()),
                Rect {
                    y: line.y + 1,
                    ..line
                },
            );
        }
    }
}

fn transfer(key: char, text: &str) -> Result<String> {
    ensure!(!text.is_empty(), "Nothing to copy");
    if key == 's' {
        let file = std::env::temp_dir().join(format!(
            "skills-{}-{}.md",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?;
        out.write_all(text.as_bytes())?;
        return Ok(format!("Saved {}", file.display()));
    }
    if key == 'o' {
        let mut out = std::io::stdout().lock();
        write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
        out.flush()?;
        return Ok("OSC 52 sent · verify by pasting".into());
    }
    let mut command = if cfg!(target_os = "macos") {
        Command::new("pbcopy")
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        Command::new("wl-copy")
    } else if std::env::var_os("DISPLAY").is_some() {
        let mut cmd = Command::new("xclip");
        cmd.args(["-selection", "clipboard"]);
        cmd
    } else {
        anyhow::bail!("No clipboard")
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Clipboard tool unavailable")?;
    let sent = child.stdin.take().unwrap().write_all(text.as_bytes());
    let status = child.wait()?;
    sent?;
    ensure!(status.success(), "Clipboard tool failed");
    Ok(format!("Copied {} bytes", text.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn navigation_keeps_read_errors() {
        let mut reader = Reader::open(PathBuf::from("/nonexistent/skills-reader-test"));
        reader.key(KeyEvent::from(KeyCode::Down));
        assert!(reader.read_error.contains("Cannot read"));
    }
    #[test]
    fn selection_survives_wrapping_resizing_and_reverse_navigation() {
        let tmp = skills::ops::DownloadDir::new("reader").unwrap();
        let path = tmp.path().join("SKILL.md");
        let raw = "## 你好\r\n\t**e\u{301}**\n末尾";
        fs::write(&path, raw).unwrap();
        let mut reader = Reader::open(path);
        reader.wrap(4);
        assert!(reader.rows.len() > 3);
        assert_eq!(reader.text(), raw);
        let mut press = |k| reader.key(KeyEvent::from(k));
        press(KeyCode::End);
        press(KeyCode::Char('v'));
        press(KeyCode::Home);
        press(KeyCode::Right);
        press(KeyCode::Right);
        press(KeyCode::Right);
        assert_eq!(reader.text(), "你好\r\n\t**e\u{301}**\n末尾");
        reader.wrap(60);
        assert_eq!(reader.text(), &raw[3..]);
        assert!(!reader.key(KeyEvent::from(KeyCode::Esc)));
        assert_eq!(reader.text(), raw);
        assert!(reader.key(KeyEvent::from(KeyCode::Esc)));
    }
}
