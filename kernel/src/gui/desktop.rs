//! The desktop: background, taskbar with a clock, and three windows (the
//! system log mirroring the console, network status, about).

use alloc::format;
use alloc::vec::Vec;

use super::window::Window;
use crate::console::fb::Framebuffer;
use crate::console::font8x16 as font;

pub const TASKBAR_H: usize = 28;
pub const BACKGROUND_TOP: u32 = 0x1a1b2e;
pub const TASKBAR_BG: u32 = 0x181825;
pub const ACCENT: u32 = 0x89b4fa;
const TASKBAR_FG: u32 = 0xcdd6f4;
const CLOCK_FG: u32 = 0x89dceb;

pub struct Desktop {
    fb: Framebuffer,
    log: Window,
    net: Window,
    about: Window,
    last_second: u64,
}

/// "HH:MM:SS" (UTC) for a Unix time.
pub fn clock(unix: u64) -> alloc::string::String {
    let s = unix % 86_400;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

impl Desktop {
    pub fn new(fb: Framebuffer) -> Self {
        let (w, h) = (fb.width, fb.height);
        let usable = h.saturating_sub(TASKBAR_H);
        let net_w = 260;
        let log_w = (w * 3 / 5).clamp(320, w.saturating_sub(net_w + 30).max(320));
        let log_h = (usable * 3 / 5).max(200);
        let mut log = Window::new("System Log", 10, 10, log_w, log_h);
        log.fg = CLOCK_FG;
        let net = Window::new("Network", w.saturating_sub(net_w + 10), 10, net_w, 120);
        let about_w = 360;
        let mut about = Window::new(
            "About AetherOS",
            w.saturating_sub(about_w + 10),
            (usable / 2).max(140),
            about_w,
            130,
        );
        about.fg = 0xf38ba8;
        Self { fb, log, net, about, last_second: u64::MAX }
    }

    fn draw_background(&mut self) {
        let h = self.fb.height.saturating_sub(TASKBAR_H);
        for y in 0..h {
            // A gentle vertical gradient from BACKGROUND_TOP.
            let v = (y * 10 / h.max(1)) as u32;
            let c = (0x1a + v) << 16 | (0x1b + v) << 8 | (0x2e + v);
            self.fb.hline(0, y, self.fb.width, c);
        }
    }

    fn draw_taskbar(&mut self) {
        let y = self.fb.height - TASKBAR_H;
        self.fb.fill_rect(0, y, self.fb.width, TASKBAR_H, TASKBAR_BG);
        self.fb.hline(0, y, self.fb.width, ACCENT);
        let ty = y + (TASKBAR_H - font::HEIGHT) / 2;
        self.fb.draw_str(8, ty, "AetherOS", ACCENT, TASKBAR_BG);
        let cpus = crate::arch::x86_64::smp::online();
        let info = format!("{cpus} CPUs");
        self.fb.draw_str(8 + 10 * font::WIDTH, ty, &info, TASKBAR_FG, TASKBAR_BG);
    }

    fn draw_clock(&mut self, unix: u64) {
        let y = self.fb.height - TASKBAR_H;
        let text = format!("{} UTC", clock(unix));
        let x = self.fb.width.saturating_sub(text.len() * font::WIDTH + 10);
        self.fb.draw_str(x, y + (TASKBAR_H - font::HEIGHT) / 2, &text, CLOCK_FG, TASKBAR_BG);
    }

    fn update_network(&mut self) {
        let c = crate::net::config();
        let up = crate::arch::x86_64::time::now_ms() / 1000;
        let text = if crate::net::nic().is_none() {
            "No network adapter\n".into()
        } else if c.ip.is_unspecified() {
            "IP: not configured\n".into()
        } else {
            format!("IP:  {}\nGW:  {}\nDNS: {}\n", c.ip, c.gateway, c.dns)
        };
        self.net.clear();
        self.net.print(None, text.as_bytes());
        self.net.print(None, format!("Up:  {}m {:02}s", up / 60, up % 60).as_bytes());
        self.net.draw_text(&mut self.fb);
    }

    /// Paints everything once.
    pub fn draw_all(&mut self) {
        self.draw_background();
        self.draw_taskbar();
        self.about.print(
            None,
            b" AetherOS, rewritten in Rust\n UEFI boot, x86-64, SMP\n ext2 on AHCI/NVMe/USB\n TCP/IP, sockets, GUI\n",
        );
        self.log.draw(&mut self.fb);
        self.net.draw(&mut self.fb);
        self.about.draw(&mut self.fb);
    }

    /// One frame: new console output into the log, clock and network
    /// status once a second.
    pub fn tick(&mut self, pending: &mut Vec<u8>) {
        crate::console::fb::drain_captured(pending);
        if !pending.is_empty() {
            self.log.print(Some(&mut self.fb), pending);
            pending.clear();
        }
        let now = crate::arch::x86_64::rtc::unix_time();
        if now != self.last_second {
            self.last_second = now;
            self.draw_clock(now);
            self.update_network();
        }
    }
}
