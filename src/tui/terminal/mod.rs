//! One focus-taking embedded terminal. The emulator and bounded input queue stay
//! on the UI thread; output workers only transport bytes. Content below 20×4 is
//! replaced by a resize hint without changing the last usable PTY size. No title
//! or clipboard callbacks are implemented, only DA1/DSR/CPR query replies.
pub(crate) mod input;
pub(crate) mod pty;

use super::event::Msg;
use super::theme::Theme;
use super::widgets::{PopupSize, PopupSurface, popup_too_small};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Paragraph,
};
use std::ffi::OsStr;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::mpsc::Sender;

#[derive(Default)]
pub struct Replies(Vec<u8>);
impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1.is_some() || i2.is_some() || params.len() > 1 {
            return;
        }
        let p = params.first().copied().unwrap_or(&[0]);
        let answer = match (c, p) {
            ('c', [0]) => "\x1b[?1;2c".to_owned(),
            ('n', [5]) => "\x1b[0n".to_owned(),
            ('n', [6]) => {
                let (row, col) = screen.cursor_position();
                format!("\x1b[{};{}R", row + 1, col + 1)
            }
            _ => return,
        };
        // At most one read chunk is processed before replies are drained.
        self.0.extend_from_slice(answer.as_bytes());
    }
}

pub fn size(area: Rect) -> PopupSize {
    let axis = |n: u16| {
        if n > 2 {
            ((u32::from(n) * 9 / 10) as u16).min(n - 2)
        } else {
            n
        }
    };
    let (w, h) = (axis(area.width), axis(area.height));
    let outer = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let inner = Rect::new(
        outer.x + u16::from(w > 0),
        outer.y + u16::from(h > 0),
        w.saturating_sub(2),
        h.saturating_sub(2),
    );
    PopupSize {
        outer,
        inner,
        usable: inner.width >= 20 && inner.height >= 4,
    }
}
fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).unwrap()
}

pub fn skill_directory(ws: &skills::Workspace, key: &str) -> anyhow::Result<PathBuf> {
    let mut config = ws.config.clone();
    config.agents.clear();
    let snapshot = skills::reconcile::inventory(&ws.root, &config)?;
    let record = snapshot
        .skills
        .iter()
        .find(|r| r.key == key)
        .ok_or_else(|| anyhow::anyhow!("Skill no longer exists: {key}"))?;
    anyhow::ensure!(
        record.status.is_present(),
        "Skill files are unavailable: {key}"
    );
    let cwd = ws.root.join(key).canonicalize()?;
    skills::skill::SkillDoc::load(&cwd)?;
    Ok(cwd)
}

pub struct Terminal {
    pub session: pty::Session,
    pub parser: vt100::Parser<Replies>,
    pub key: String,
    pub cwd: PathBuf,
    pub close_prompt: bool,
    pub mouse_pressed: bool,
    pub content: Rect,
}
impl Terminal {
    pub fn open(
        program: &OsStr,
        key: String,
        cwd: PathBuf,
        area: Rect,
        tx: Sender<Msg>,
    ) -> anyhow::Result<Self> {
        let geometry = size(area);
        let (rows, cols) = if geometry.usable {
            (geometry.inner.height, geometry.inner.width)
        } else {
            (4, 20)
        };
        let session = pty::Session::spawn(program, &cwd, rows, cols, tx)?;
        Ok(Self {
            session,
            parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), 1000, Replies::default()),
            key,
            cwd,
            close_prompt: false,
            mouse_pressed: false,
            content: Rect::default(),
        })
    }
    pub fn service(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.session.flush();
        for output in self.session.drain() {
            if let pty::Output::Data(bytes) = output {
                self.parser.process(&bytes);
                let (_, replies) = self.parser.screen_and_callbacks_mut();
                self.session.write(&std::mem::take(&mut replies.0));
            }
        }
        self.session.try_wait()
    }
    fn send(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.parser.screen_mut().set_scrollback(0);
        self.session.write(bytes);
    }
    fn scroll(&mut self, delta: isize) {
        let screen = self.parser.screen_mut();
        screen.set_scrollback(screen.scrollback().saturating_add_signed(delta));
    }
    // true means a confirmed hangup. The owner drops us and refreshes the Library.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if self.close_prompt {
            self.close_prompt = false;
            if input::close_key(key) {
                self.send(&[28]);
            } else if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                return true;
            }
            return false;
        }
        if input::close_key(key) {
            self.close_prompt = true;
            return false;
        }
        if key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let page = self.parser.screen().size().0.get() as isize;
            self.scroll(if key.code == KeyCode::PageUp {
                page
            } else {
                -page
            });
            return false;
        }
        self.send(&input::key(key, self.parser.screen().application_cursor()));
        false
    }
    pub fn on_paste(&mut self, text: &str) {
        if self.close_prompt {
            self.close_prompt = false;
            return;
        }
        self.parser.screen_mut().set_scrollback(0);
        self.session
            .write_paste(&input::paste(text, self.parser.screen().bracketed_paste()));
    }
    pub fn on_mouse(&mut self, mut event: MouseEvent) {
        if self.mouse_pressed
            && !self.content.is_empty()
            && matches!(event.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_))
        {
            event.column = event.column.clamp(self.content.x, self.content.right() - 1);
            event.row = event.row.clamp(self.content.y, self.content.bottom() - 1);
        }
        if matches!(event.kind, MouseEventKind::Up(_)) {
            self.mouse_pressed = false;
        }
        if self.close_prompt || !self.content.contains((event.column, event.row).into()) {
            return;
        }
        let screen = self.parser.screen();
        if screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
            if matches!(event.kind, MouseEventKind::Down(_)) {
                self.mouse_pressed = true;
            }
            self.send(&input::mouse(
                event,
                self.content,
                screen.mouse_protocol_mode(),
                screen.mouse_protocol_encoding(),
            ));
        } else if matches!(
            event.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            let up = event.kind == MouseEventKind::ScrollUp;
            if screen.alternate_screen() {
                let key = KeyEvent::new(
                    if up { KeyCode::Up } else { KeyCode::Down },
                    KeyModifiers::NONE,
                );
                let bytes = input::key(key, screen.application_cursor()).repeat(3);
                self.send(&bytes);
            } else {
                self.scroll(if up { 3 } else { -3 });
            }
        }
    }
    pub fn cursor_visible(&self) -> bool {
        !self.content.is_empty()
            && !self.parser.screen().hide_cursor()
            && self.parser.screen().scrollback() == 0
            && !self.close_prompt
    }
    pub fn draw(&mut self, f: &mut Frame, area: Rect, theme: &Theme) {
        let geometry = size(area);
        f.render_widget(PopupSurface, geometry.outer);
        let scrolled = self.parser.screen().scrollback();
        let indicator = if scrolled > 0 {
            format!(" ↑ {scrolled}")
        } else {
            String::new()
        };
        let title = super::app::middle_ellipsis(
            &format!(
                " Terminal · {} · {}{indicator} ",
                self.key,
                self.cwd.display()
            ),
            geometry.outer.width.saturating_sub(2) as usize,
        );
        f.render_widget(theme.block(title, true), geometry.outer);
        self.content = Rect::default();
        if !geometry.usable {
            popup_too_small(f, geometry, theme);
            return;
        }
        self.content = geometry.inner;
        let (rows, cols) = (nz(self.content.height), nz(self.content.width));
        if self.parser.screen().size() != (rows, cols) {
            self.parser.set_size(rows, cols);
            let _ = self.session.resize(rows.get(), cols.get());
        }
        render_screen(f, self.content, self.parser.screen());
        if self.close_prompt {
            let prompt = Rect::new(
                self.content.x,
                self.content.bottom() - 1,
                self.content.width,
                1,
            );
            f.render_widget(
                Paragraph::new("End the shell and close the terminal? y / n")
                    .style(theme.selected()),
                prompt,
            );
        } else if self.cursor_visible() {
            let (row, col) = self.parser.screen().cursor_position();
            f.set_cursor_position((
                self.content.x + col.min(cols.get() - 1),
                self.content.y + row.min(rows.get() - 1),
            ));
        }
    }
}

fn color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}
pub fn render_screen(f: &mut Frame, area: Rect, screen: &vt100::Screen) {
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::default()
                .fg(color(cell.fgcolor()))
                .bg(color(cell.bgcolor()));
            for (enabled, modifier) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if enabled {
                    style = style.add_modifier(modifier);
                }
            }
            let contents = cell.contents();
            f.buffer_mut().set_stringn(
                area.x + col,
                area.y + row,
                if contents.is_empty() { " " } else { contents },
                (area.width - col) as usize,
                style,
            );
        }
    }
}

pub fn shell(program: Option<&OsStr>) -> &OsStr {
    program
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OsStr::new("/bin/sh"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_replies_and_sizes() {
        let mut parser = vt100::Parser::new_with_callbacks(nz(4), nz(20), 1000, Replies::default());
        parser.process(b"\x1b[c\x1b[0c\x1b[5n\x1b[2;3H\x1b[6n");
        assert_eq!(
            parser.screen_and_callbacks_mut().1.0,
            b"\x1b[?1;2c\x1b[?1;2c\x1b[0n\x1b[2;3R"
        );
        for width in 0..100 {
            for height in 0..30 {
                let s = size(Rect::new(0, 0, width, height));
                assert!(s.outer.right() <= width && s.outer.bottom() <= height);
            }
        }
        assert!(!size(Rect::new(0, 0, 20, 4)).usable);
        assert!(size(Rect::new(0, 0, 100, 30)).usable);
    }
    #[test]
    fn renderer_cjk_colors_inverse() {
        let mut parser = vt100::Parser::new(nz(4), nz(20), 1000);
        parser.process("\x1b[31;44;1;2;3;4;7m中文".as_bytes());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 4)).unwrap();
        term.draw(|f| render_screen(f, f.area(), parser.screen()))
            .unwrap();
        let cell = &term.backend().buffer()[(0, 0)];
        assert_eq!(cell.symbol(), "中");
        assert_eq!(cell.fg, Color::Indexed(1));
        assert_eq!(cell.bg, Color::Indexed(4));
        assert!(cell.modifier.contains(
            Modifier::REVERSED | Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED
        ));
        assert_eq!(term.backend().buffer()[(2, 0)].symbol(), "文");
        assert_eq!(parser.screen().cursor_position(), (0, 4));
    }
}
