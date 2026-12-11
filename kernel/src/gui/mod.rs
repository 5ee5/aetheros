//! A framebuffer desktop, drawn by one kernel thread at 20 frames a second.

pub mod desktop;
pub mod window;

mod tests;

/// Takes the screen from the text console and starts the desktop thread.
pub fn start() {
    let Some(fb) = crate::console::fb::take() else {
        log::info!("gui: no framebuffer, desktop disabled");
        return;
    };
    let (w, h) = (fb.width, fb.height);
    crate::sched::spawn("desktop", move || {
        let mut d = desktop::Desktop::new(fb);
        d.draw_all();
        let mut pending = alloc::vec::Vec::new();
        loop {
            d.tick(&mut pending);
            let _ = crate::sched::sleep_ms(50);
        }
    });
    log::info!("gui: desktop started on {w}x{h}");
}
