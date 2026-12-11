use super::desktop::clock;
use super::window::Window;
use crate::check_eq;

fn window_text() {
    // 10 columns x 3 rows of text.
    let mut w = Window::new("t", 0, 0, 10 * 8 + 4, 3 * 16 + 24);
    check_eq!((w.cols(), w.rows()), (10, 3));
    w.print(None, b"hello\nworld");
    check_eq!(w.text(), ["hello", "world"]);
    // Wrapping and scrolling: the oldest rows go.
    w.print(None, b"\n0123456789abc");
    check_eq!(w.text(), ["world", "0123456789", "abc"]);
    // Escape sequences and stray control bytes are dropped; backspace
    // and tabs edit the line.
    w.clear();
    w.print(None, b"\x1b[2Jab\x07c\x08d\te");
    check_eq!(w.text(), ["abd e"]);
}
crate::ktest!("gui", window_text);

fn clock_format() {
    check_eq!(clock(0), "00:00:00");
    check_eq!(clock(1_796_466_303), "10:25:03");
}
crate::ktest!("gui", clock_format);
