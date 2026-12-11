//! Decorated windows with a scrolling text area.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use crate::console::fb::Framebuffer;
use crate::console::font8x16 as font;

pub const BORDER: usize = 2;
pub const TITLE_H: usize = 20;

const TITLE_BG: u32 = 0x3366cc;
const TITLE_FG: u32 = 0xffffff;
const FRAME: u32 = 0x444444;
pub const CLIENT_BG: u32 = 0x1e1e2e;
pub const TEXT_FG: u32 = 0xcdd6f4;

pub struct Window {
    pub title: String,
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub fg: u32,
    pub bg: u32,
    /// The visible text, one entry per row (the last is being written).
    lines: VecDeque<Vec<u8>>,
    /// Inside an ANSI escape sequence (which we skip): 1 after ESC, 2 in
    /// the parameters of a CSI sequence.
    escape: u8,
}

impl Window {
    pub fn new(title: &str, x: usize, y: usize, w: usize, h: usize) -> Self {
        let mut lines = VecDeque::new();
        lines.push_back(Vec::new());
        Self { title: title.into(), x, y, w, h, fg: TEXT_FG, bg: CLIENT_BG, lines, escape: 0 }
    }

    fn client(&self) -> (usize, usize, usize, usize) {
        (
            self.x + BORDER,
            self.y + TITLE_H + BORDER,
            self.w.saturating_sub(2 * BORDER),
            self.h.saturating_sub(TITLE_H + 2 * BORDER),
        )
    }

    pub fn cols(&self) -> usize {
        self.client().2 / font::WIDTH
    }

    pub fn rows(&self) -> usize {
        self.client().3 / font::HEIGHT
    }

    /// Frame, title bar and text.
    pub fn draw(&self, fb: &mut Framebuffer) {
        fb.fill_rect(self.x, self.y, self.w, self.h, FRAME);
        fb.fill_rect(
            self.x + BORDER,
            self.y + BORDER,
            self.w - 2 * BORDER,
            TITLE_H - BORDER,
            TITLE_BG,
        );
        let ty = self.y + BORDER + (TITLE_H - BORDER - font::HEIGHT) / 2;
        let max = (self.w - 2 * BORDER - 12) / font::WIDTH;
        let title: String = self.title.chars().take(max).collect();
        fb.draw_str(self.x + BORDER + 6, ty, &title, TITLE_FG, TITLE_BG);
        self.draw_text(fb);
    }

    /// Repaints the client area from the text buffer.
    pub fn draw_text(&self, fb: &mut Framebuffer) {
        let (cx, cy, cw, ch) = self.client();
        fb.fill_rect(cx, cy, cw, ch, self.bg);
        for (row, line) in self.lines.iter().enumerate() {
            self.draw_line(fb, row, line);
        }
    }

    fn draw_line(&self, fb: &mut Framebuffer, row: usize, line: &[u8]) {
        let (cx, cy, cw, _) = self.client();
        let y = cy + row * font::HEIGHT;
        fb.fill_rect(cx, y, cw, font::HEIGHT, self.bg);
        for (col, &c) in line.iter().enumerate() {
            fb.draw_glyph(cx + col * font::WIDTH, y, c, self.fg, self.bg);
        }
    }

    /// Clears the text.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push_back(Vec::new());
    }

    /// Appends `text`, wrapping long lines and scrolling when full, and
    /// repaints what changed on `fb` (if given).
    pub fn print(&mut self, fb: Option<&mut Framebuffer>, text: &[u8]) {
        let (cols, rows) = (self.cols().max(1), self.rows().max(1));
        let first_dirty_before = self.lines.len() - 1;
        let mut scrolled = false;
        for &c in text {
            match (self.escape, c) {
                (0, 0x1b) => {
                    self.escape = 1;
                    continue;
                }
                (1, b'[') => {
                    self.escape = 2;
                    continue;
                }
                (1, _) => {
                    self.escape = 0;
                    continue;
                }
                (2, 0x40..=0x7e) => {
                    self.escape = 0;
                    continue;
                }
                (2, _) => continue,
                _ => {}
            }
            match c {
                b'\n' => self.lines.push_back(Vec::new()),
                b'\r' => {}
                0x08 => {
                    self.lines.back_mut().map(|l| l.pop());
                }
                b'\t' => {
                    let l = self.lines.back_mut().unwrap();
                    let n = 4 - l.len() % 4;
                    l.extend(core::iter::repeat_n(b' ', n));
                }
                0x20..=0x7e => {
                    if self.lines.back().is_some_and(|l| l.len() >= cols) {
                        self.lines.push_back(Vec::new());
                    }
                    self.lines.back_mut().unwrap().push(c);
                }
                _ => {} // other control bytes and escape sequences are dropped
            }
            while self.lines.len() > rows {
                self.lines.pop_front();
                scrolled = true;
            }
            if self.lines.back().is_some_and(|l| l.len() > cols) {
                let l = self.lines.back_mut().unwrap();
                l.truncate(cols);
            }
        }
        let Some(fb) = fb else { return };
        if scrolled {
            self.draw_text(fb);
        } else {
            for row in first_dirty_before..self.lines.len() {
                self.draw_line(fb, row, &self.lines[row]);
            }
        }
    }

    /// The visible text (for tests).
    pub fn text(&self) -> Vec<String> {
        self.lines.iter().map(|l| String::from_utf8_lossy(l).into_owned()).collect()
    }
}
