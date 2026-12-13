//! Serial-driven smoke tests: boot an image in QEMU, then match/send lines.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use wait_timeout::ChildExt;

use crate::qemu::{DiskBus, Machine};

/// QEMU exit status for `isa-debug-exit` value 0x10 (kernel says success).
pub const EXIT_SUCCESS: i32 = 33;
/// QEMU exit status for `isa-debug-exit` value 0x11 (kernel reports failure).
pub const EXIT_FAILURE: i32 = 35;

#[allow(dead_code)] // Send/SendRaw drive the interactive scenarios of later stages.
pub enum Step {
    /// Wait until the regex matches output after the previous match.
    Expect(&'static str, u64),
    /// Type a line on the serial console (a newline is appended).
    Send(&'static str),
    /// Send raw bytes (e.g. "\x03" for Ctrl+C).
    SendRaw(&'static str),
    /// Run a QEMU monitor command (e.g. `sendkey a` for PS/2 input).
    Monitor(&'static str),
    /// Pause (e.g. to let the screen change).
    Wait(u64),
    /// Take a screenshot and check it.
    Screen(fn(&Screenshot) -> Result<(), String>),
    /// Take a screenshot and require that this region (x, y, w, h; negative
    /// x and y count from the right and bottom) changed since the previous
    /// one.
    ScreenChanges(i64, i64, i64, i64),
}

/// A QEMU `screendump` (PPM) as 0xRRGGBB pixels.
pub struct Screenshot {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

impl Screenshot {
    pub fn at(&self, x: usize, y: usize) -> u32 {
        self.pixels[y * self.width + x]
    }

    /// Counts the pixels of `color` in a rectangle.
    pub fn count(&self, x: usize, y: usize, w: usize, h: usize, color: u32) -> usize {
        (y..(y + h).min(self.height))
            .flat_map(|yy| (x..(x + w).min(self.width)).map(move |xx| (xx, yy)))
            .filter(|&(xx, yy)| self.at(xx, yy) == color)
            .count()
    }

    fn region(&self, x: i64, y: i64, w: i64, h: i64) -> Vec<u32> {
        let x = if x < 0 { self.width as i64 + x } else { x };
        let y = if y < 0 { self.height as i64 + y } else { y };
        let mut out = Vec::new();
        for yy in y.max(0)..(y + h).min(self.height as i64) {
            for xx in x.max(0)..(x + w).min(self.width as i64) {
                out.push(self.at(xx as usize, yy as usize));
            }
        }
        out
    }

    fn parse_ppm(data: &[u8]) -> Result<Self> {
        // "P6\n<w> <h>\n<max>\n" then RGB bytes.
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while i < data.len() && data[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < data.len() && !data[i].is_ascii_whitespace() {
                i += 1;
            }
            if start == i {
                bail!("truncated PPM header");
            }
            fields.push(std::str::from_utf8(&data[start..i])?.to_string());
        }
        if fields[0] != "P6" || fields[3] != "255" {
            bail!("unsupported screendump format {:?}", &fields[..]);
        }
        let (width, height): (usize, usize) = (fields[1].parse()?, fields[2].parse()?);
        let body = &data[i + 1..];
        if body.len() < width * height * 3 {
            bail!("truncated PPM body");
        }
        let pixels = body.as_chunks::<3>().0[..width * height]
            .iter()
            .map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32)
            .collect();
        Ok(Self { width, height, pixels })
    }
}

fn screendump(sock: &Path, out: &Path) -> Result<Screenshot> {
    let _ = std::fs::remove_file(out);
    monitor_command(sock, &format!("screendump {}", out.display()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(data) = std::fs::read(out)
            && let Ok(shot) = Screenshot::parse_ppm(&data)
        {
            return Ok(shot);
        }
        if Instant::now() > deadline {
            bail!("no screendump appeared at {}", out.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub struct Scenario {
    pub name: &'static str,
    pub cmdline: &'static str,
    pub bus: DiskBus,
    pub smp: u32,
    pub net: bool,
    pub usb_keyboard: bool,
    pub steps: Vec<Step>,
    /// Expected QEMU exit status; `None` means kill QEMU after the steps.
    pub exit: Option<i32>,
    /// Output that must never appear (in addition to the default set).
    pub forbid: Vec<&'static str>,
    /// Replace the default forbidden set (for deliberate-crash tests).
    pub allow_crash: bool,
}

impl Scenario {
    pub fn new(name: &'static str, cmdline: &'static str) -> Self {
        Self {
            name,
            cmdline,
            bus: DiskBus::Ahci,
            smp: 4,
            net: false,
            usb_keyboard: false,
            steps: Vec::new(),
            exit: Some(EXIT_SUCCESS),
            forbid: Vec::new(),
            allow_crash: false,
        }
    }
}

const DEFAULT_FORBID: &[&str] =
    &[r"(?i)kernel panic", r"(?i)triple fault", r"(?i)unhandled", r"ktest: FAIL"];

struct Console {
    rx: Receiver<Vec<u8>>,
    text: String,
    cursor: usize,
    log: File,
}

impl Console {
    fn pump(&mut self, wait: Duration) {
        if let Ok(chunk) = self.rx.recv_timeout(wait) {
            self.absorb(chunk);
            while let Ok(more) = self.rx.try_recv() {
                self.absorb(more);
            }
        }
    }

    fn absorb(&mut self, chunk: Vec<u8>) {
        let _ = self.log.write_all(&chunk);
        self.text.push_str(&String::from_utf8_lossy(&chunk).replace('\r', ""));
    }

    fn expect(&mut self, child: &mut Child, pattern: &str, secs: u64) -> Result<()> {
        let re = Regex::new(&format!("(?m){pattern}"))?;
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(m) = re.find(&self.text[self.cursor..]) {
                self.cursor += m.end();
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("timed out after {secs}s waiting for /{pattern}/");
            }
            if let Some(status) = child.try_wait()? {
                self.pump(Duration::from_millis(200));
                if re.is_match(&self.text[self.cursor..]) {
                    continue;
                }
                bail!("QEMU exited ({status}) while waiting for /{pattern}/");
            }
            self.pump(Duration::from_millis(100));
        }
    }
}

/// A connection to the QEMU human monitor.
struct Monitor {
    stream: UnixStream,
}

impl Monitor {
    fn connect(sock: &Path) -> Result<Self> {
        let stream = UnixStream::connect(sock).context("connecting to the QEMU monitor")?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut m = Self { stream };
        m.read_to_prompt();
        Ok(m)
    }

    /// Reads until the `(qemu) ` prompt, giving up after two seconds.
    fn read_to_prompt(&mut self) -> String {
        let end = Instant::now() + Duration::from_secs(2);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while Instant::now() < end && !out.ends_with(b"(qemu) ") {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => {} // read timeout: keep waiting until `end`
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Runs a command and returns its output (with the echoed command).
    fn command(&mut self, cmd: &str) -> Result<String> {
        self.stream.write_all(format!("{cmd}\n").as_bytes())?;
        Ok(self.read_to_prompt())
    }
}

/// Sends one command to the QEMU human monitor.
fn monitor_command(sock: &Path, cmd: &str) -> Result<()> {
    Monitor::connect(sock)?.command(cmd).map(drop)
}

/// Where the kernel image is linked; return addresses below it end a walk.
const KERNEL_BASE: u64 = 0xffff_ffff_8000_0000;

/// Where every vCPU of a guest that stopped making progress is: halted or
/// running, interrupts on or off, and a frame-pointer backtrace read through
/// the monitor (the kernel keeps frame pointers).
fn vcpu_report(sock: &Path, elf: &Path) -> Result<String> {
    use std::fmt::Write as _;
    let mut mon = Monitor::connect(sock)?;
    let regs = mon.command("info registers -a")?;
    let cpu_re = Regex::new(r"CPU#(\d+)")?;
    let reg_re = Regex::new(r"\b(RIP|RBP|RFL|HLT)=([0-9a-f]+)")?;
    let mem_re = Regex::new(r":\s+0x([0-9a-f]+)\s+0x([0-9a-f]+)")?;
    let starts: Vec<(usize, u32)> = cpu_re
        .captures_iter(&regs)
        .filter_map(|c| Some((c.get(0)?.start(), c[1].parse().ok()?)))
        .collect();
    let mut report = String::new();
    for (i, &(start, cpu)) in starts.iter().enumerate() {
        let section = &regs[start..starts.get(i + 1).map_or(regs.len(), |s| s.0)];
        let reg = |name: &str| {
            reg_re
                .captures_iter(section)
                .find(|c| &c[1] == name)
                .and_then(|c| u64::from_str_radix(&c[2], 16).ok())
        };
        let (Some(rip), Some(rbp), Some(rflags)) = (reg("RIP"), reg("RBP"), reg("RFL")) else {
            continue;
        };
        // Return addresses are listed one byte back, inside the call, so
        // they resolve to the calling line rather than the one after it.
        let mut frames = vec![rip];
        mon.command(&format!("cpu {cpu}"))?;
        let mut fp = rbp;
        // Same walk as the kernel's own panic backtrace, stopping at the
        // first return address outside the kernel image.
        for _ in 0..24 {
            if fp < 0xffff_8000_0000_0000 || !fp.is_multiple_of(8) {
                break;
            }
            let out = mon.command(&format!("x /2gx {fp:#x}"))?;
            let Some(c) = mem_re.captures(&out) else { break };
            let (Ok(next), Ok(ret)) =
                (u64::from_str_radix(&c[1], 16), u64::from_str_radix(&c[2], 16))
            else {
                break;
            };
            if ret < KERNEL_BASE {
                break;
            }
            frames.push(ret - 1);
            if next <= fp {
                break;
            }
            fp = next;
        }
        let _ = writeln!(
            report,
            "cpu {cpu}: {}, interrupts {}",
            if reg("HLT") == Some(1) { "halted" } else { "running" },
            if rflags & 0x200 != 0 { "on" } else { "off" }
        );
        for line in crate::symbolize::symbolize(elf, &frames) {
            let _ = writeln!(report, "  {line}");
        }
    }
    Ok(report)
}

/// Runs one scenario against a prepared disk image. `log_path` receives the
/// raw serial output.
pub fn run(s: &Scenario, image: &Path, log_path: &Path, kernel_elf: &Path) -> Result<()> {
    // Always present: besides input and screenshots, it is how a hung guest
    // gets diagnosed (see `vcpu_report`).
    let monitor_path = log_path.with_extension("mon");
    let mut shots = 0;
    let mut next_shot_path = || {
        shots += 1;
        log_path.with_extension(format!("{shots}.ppm"))
    };
    let mut last_shot: Option<Screenshot> = None;
    let _ = std::fs::remove_file(&monitor_path);
    let machine = Machine {
        image,
        bus: s.bus,
        smp: s.smp,
        memory_mib: 512,
        net: s.net,
        usb_keyboard: s.usb_keyboard,
        headless: true,
        monitor: Some(monitor_path.clone()),
        extra: Vec::new(),
    };
    let mut child = machine
        .command()?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("spawning qemu-system-x86_64")?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut con = Console { rx, text: String::new(), cursor: 0, log: File::create(log_path)? };

    let result = (|| -> Result<()> {
        for step in &s.steps {
            match step {
                Step::Expect(p, secs) => con.expect(&mut child, p, *secs)?,
                Step::Send(line) => {
                    stdin.write_all(line.as_bytes())?;
                    stdin.write_all(b"\r")?;
                    stdin.flush()?;
                }
                Step::SendRaw(bytes) => {
                    stdin.write_all(bytes.as_bytes())?;
                    stdin.flush()?;
                }
                Step::Monitor(cmd) => monitor_command(&monitor_path, cmd)?,
                Step::Wait(ms) => {
                    let until = Instant::now() + Duration::from_millis(*ms);
                    while let Some(left) = until.checked_duration_since(Instant::now()) {
                        con.pump(left);
                    }
                }
                Step::Screen(check) => {
                    let shot_path = next_shot_path();
                    let shot = screendump(&monitor_path, &shot_path)?;
                    if let Err(e) = check(&shot) {
                        bail!("screen check failed: {e} (see {})", shot_path.display());
                    }
                    last_shot = Some(shot);
                }
                Step::ScreenChanges(x, y, w, h) => {
                    let shot = screendump(&monitor_path, &next_shot_path())?;
                    let Some(prev) = &last_shot else {
                        bail!("ScreenChanges needs an earlier screenshot")
                    };
                    if prev.region(*x, *y, *w, *h) == shot.region(*x, *y, *w, *h) {
                        bail!("screen region {x},{y} {w}x{h} did not change");
                    }
                    last_shot = Some(shot);
                }
            }
        }
        match s.exit {
            Some(want) => {
                let status = child.wait_timeout(Duration::from_secs(60))?;
                con.pump(Duration::from_millis(200));
                match status.and_then(|st| st.code()) {
                    Some(code) if code == want => Ok(()),
                    Some(code) => bail!("QEMU exit status {code}, expected {want}"),
                    None => bail!("QEMU did not exit (expected status {want})"),
                }
            }
            None => Ok(()),
        }
    })();

    // A guest that is still running after a failed step is stuck somewhere:
    // record where before killing it.
    let vcpus = (result.is_err() && matches!(child.try_wait(), Ok(None)))
        .then(|| vcpu_report(&monitor_path, kernel_elf));
    let _ = child.kill();
    let _ = child.wait();
    con.pump(Duration::from_millis(100));

    let mut problems = Vec::new();
    if let Err(e) = result {
        problems.push(format!("{e:#}"));
    }
    let defaults: &[&str] = if s.allow_crash { &[] } else { DEFAULT_FORBID };
    for pat in defaults.iter().chain(&s.forbid) {
        if let Some(m) = Regex::new(&format!("(?m){pat}"))?.find(&con.text) {
            let line = con.text[..m.start()].lines().count() + 1;
            problems.push(format!("forbidden output /{pat}/ on line {line}"));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    eprintln!("---- serial tail ({}) ----", log_path.display());
    let tail: Vec<&str> = con.text.lines().rev().take(40).collect();
    for l in tail.iter().rev() {
        eprintln!("{l}");
    }
    crate::symbolize::print_backtraces(&con.text, kernel_elf);
    match vcpus {
        Some(Ok(report)) => eprint!("---- vCPUs when the step failed ----\n{report}"),
        Some(Err(e)) => eprintln!("---- vCPUs: could not read them: {e:#} ----"),
        None => {}
    }
    bail!("{}", problems.join("; "))
}
