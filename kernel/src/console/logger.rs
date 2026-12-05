//! `log` backend writing through [`super::print`]. Info messages are printed
//! bare (they carry their own `subsystem:` prefix); other levels are tagged.

use log::{Level, LevelFilter, Log, Metadata, Record};

struct KernelLogger;

static LOGGER: KernelLogger = KernelLogger;

impl Log for KernelLogger {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let tag = match record.level() {
            Level::Info => return super::print(format_args!("{}\n", record.args())),
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Debug => "debug",
            Level::Trace => "trace",
        };
        super::print(format_args!("{tag}: {}\n", record.args()));
    }

    fn flush(&self) {}
}

pub fn init(max: LevelFilter) {
    // Only fails if called twice; harmless.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(max);
}
