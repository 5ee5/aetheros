//! Framebuffer text console (8x16 glyphs) on the GOP linear framebuffer.

use core::fmt::{self, Write};

use bootinfo::{FramebufferFormat, FramebufferInfo};

use super::font8x16 as font;
use crate::mem::addr::PhysAddr;
use crate::sync::IrqSpinLock;

pub const BACKGROUND: u32 = 0x0010_1820;
const FOREGROUND: u32 = 0x00d0_d8e0;

/// A linear 32-bpp framebuffer reached through the direct map.
pub struct Framebuffer {
    base: *mut u32,
    pub width: usize,
    pub height: usize,
    stride: usize,
    format: FramebufferFormat,
}

// SAFETY: the framebuffer is plain memory owned by whoever holds the lock.
unsafe impl Send for Framebuffer {}

impl Framebuffer {
    /// # Safety
    /// `info` must describe a real, direct-mapped 32-bpp framebuffer.
    pub unsafe fn new(info: &FramebufferInfo) -> Option<Self> {
        if info.base == 0 || info.width == 0 {
            return None;
        }
        Some(Self {
            base: PhysAddr::new(info.base).to_virt().as_mut_ptr(),
            width: info.width as usize,
            height: info.height as usize,
            stride: info.pixels_per_scanline as usize,
            format: info.format,
        })
    }

    /// Converts 0x00RRGGBB to the device pixel format.
    fn encode(&self, rgb: u32) -> u32 {
        match self.format {
            FramebufferFormat::Rgb => {
                let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
                b << 16 | g << 8 | r
            }
            _ => rgb, // BGR (and the common bitmask layout) is 0x00RRGGBB
        }
    }

    pub fn put_pixel(&mut self, x: usize, y: usize, rgb: u32) {
        if x < self.width && y < self.height {
            let px = self.encode(rgb);
            // SAFETY: bounds checked above; the buffer is stride*height pixels.
            unsafe { self.base.add(y * self.stride + x).write_volatile(px) };
        }
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, rgb: u32) {
        let px = self.encode(rgb);
        for row in y..(y + h).min(self.height) {
            for col in x..(x + w).min(self.width) {
                // SAFETY: clipped to the framebuffer.
                unsafe { self.base.add(row * self.stride + col).write_volatile(px) };
            }
        }
    }

    pub fn draw_glyph(&mut self, x: usize, y: usize, c: u8, fg: u32, bg: u32) {
        for (dy, bits) in font::glyph(c).iter().enumerate() {
            for dx in 0..font::WIDTH {
                let on = bits & (0x80 >> dx) != 0;
                self.put_pixel(x + dx, y + dy, if on { fg } else { bg });
            }
        }
    }

    /// Scrolls the whole framebuffer up by `rows` pixel rows.
    fn scroll_up(&mut self, rows: usize, bg: u32) {
        let keep = self.height - rows;
        // SAFETY: both ranges lie inside the framebuffer; `copy` handles overlap.
        unsafe {
            core::ptr::copy(self.base.add(rows * self.stride), self.base, keep * self.stride)
        };
        self.fill_rect(0, keep, self.width, rows, bg);
    }
}

struct TextConsole {
    fb: Framebuffer,
    col: usize,
    row: usize,
}

impl TextConsole {
    fn cols(&self) -> usize {
        self.fb.width / font::WIDTH
    }
    fn rows(&self) -> usize {
        self.fb.height / font::HEIGHT
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows() {
            self.row += 1;
        } else {
            self.fb.scroll_up(font::HEIGHT, BACKGROUND);
        }
    }

    fn put(&mut self, c: u8) {
        match c {
            b'\n' => self.newline(),
            b'\r' => self.col = 0,
            _ => {
                if self.col >= self.cols() {
                    self.newline();
                }
                let (x, y) = (self.col * font::WIDTH, self.row * font::HEIGHT);
                self.fb.draw_glyph(x, y, c, FOREGROUND, BACKGROUND);
                self.col += 1;
            }
        }
    }
}

impl Write for TextConsole {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.bytes().for_each(|b| self.put(b));
        Ok(())
    }
}

static CONSOLE: IrqSpinLock<Option<TextConsole>> = IrqSpinLock::new(None);

/// Takes over the framebuffer; returns its size.
pub fn init(info: &FramebufferInfo) -> Option<(usize, usize)> {
    // SAFETY: the loader filled `info` from GOP; the direct map covers it.
    let mut fb = unsafe { Framebuffer::new(info)? };
    fb.fill_rect(0, 0, fb.width, fb.height, BACKGROUND);
    let size = (fb.width, fb.height);
    *CONSOLE.lock() = Some(TextConsole { fb, col: 0, row: 0 });
    Some(size)
}

pub fn write_fmt(args: fmt::Arguments) {
    if let Some(console) = CONSOLE.lock().as_mut() {
        let _ = console.write_fmt(args);
    }
}

pub fn write_bytes(bytes: &[u8]) {
    if let Some(console) = CONSOLE.lock().as_mut() {
        bytes.iter().for_each(|&b| console.put(b));
    }
}
