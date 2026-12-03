//! The `log` to `tracing` bridge, with one change: library warnings that are
//! known to be harmless are passed on at debug level.
//!
//! - `notify` (inotify) warns "Unable to remove the path from the watches:
//!   WatchNotFound" when a watched folder is deleted: the parent's `DELETE`
//!   and the folder's own `DELETE_SELF` both queue the same removal, and the
//!   second finds the watch gone. Nothing is lost.
//!
//! Install it after the global `tracing` subscriber, in place of the bridge
//! `tracing_subscriber`'s `init()` would set up.
//!
//! [`EscapedFields`] is the one boundary every log line passes: give it to
//! the subscriber (`fmt().fmt_fields(EscapedFields)`), and no control
//! character of a name from the remote or the file system reaches the log
//! raw, whatever the line that logs it.

use log::{Level, Log, Metadata, Record};
use tracing_log::LogTracer;

struct Bridge(LogTracer);

/// The level a `log` record is passed on at.
fn level_for(r: &Record<'_>) -> Level {
    if r.level() == Level::Warn
        && r.target().starts_with("notify")
        && r.args()
            .to_string()
            .starts_with("Unable to remove the path from the watches")
    {
        return Level::Debug;
    }
    r.level()
}

impl Log for Bridge {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        self.0.enabled(m)
    }

    fn log(&self, r: &Record<'_>) {
        let level = level_for(r);
        if level == r.level() {
            return self.0.log(r);
        }
        let mut b = Record::builder();
        b.level(level)
            .target(r.target())
            .args(*r.args())
            .module_path(r.module_path())
            .file(r.file())
            .line(r.line());
        self.0.log(&b.build());
    }

    fn flush(&self) {}
}

/// Route `log` records into `tracing`, up to the current subscriber's
/// maximum level. Fails if a `log` logger is already installed.
pub fn init() -> Result<(), log::SetLoggerError> {
    let max = tracing::level_filters::LevelFilter::current();
    let max = match max.into_level() {
        None => log::LevelFilter::Off,
        Some(tracing::Level::ERROR) => log::LevelFilter::Error,
        Some(tracing::Level::WARN) => log::LevelFilter::Warn,
        Some(tracing::Level::INFO) => log::LevelFilter::Info,
        Some(tracing::Level::DEBUG) => log::LevelFilter::Debug,
        Some(tracing::Level::TRACE) => log::LevelFilter::Trace,
    };
    log::set_boxed_logger(Box::new(Bridge(LogTracer::new())))?;
    log::set_max_level(max);
    Ok(())
}

/// The fields of a log line as `tracing_subscriber`'s default formats
/// them (the message, then `name=value`, without the `log.*` fields of a
/// bridged `log` record), with every control character escaped
/// ([`livesync_model::shown::escape_controls`]): a path or name with a
/// newline or an escape sequence can neither forge a log line nor drive the
/// terminal. A log line is one line.
#[derive(Debug, Clone, Copy, Default)]
pub struct EscapedFields;

impl<'w> tracing_subscriber::fmt::FormatFields<'w> for EscapedFields {
    fn format_fields<R: tracing_subscriber::field::RecordFields>(
        &self,
        mut writer: tracing_subscriber::fmt::format::Writer<'w>,
        fields: R,
    ) -> std::fmt::Result {
        let mut v = EscapingVisitor {
            writer: &mut writer,
            first: true,
            result: Ok(()),
        };
        fields.record(&mut v);
        v.result
    }
}

struct EscapingVisitor<'a, 'w> {
    writer: &'a mut tracing_subscriber::fmt::format::Writer<'w>,
    first: bool,
    result: std::fmt::Result,
}

impl tracing::field::Visit for EscapingVisitor<'_, '_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if self.result.is_err() || field.name().starts_with("log.") {
            return;
        }
        let text = format!("{value:?}");
        let text = livesync_model::shown::escape_controls(&text);
        let sep = if std::mem::take(&mut self.first) { "" } else { " " };
        self.result = if field.name() == "message" {
            write!(self.writer, "{sep}{text}")
        } else {
            write!(self.writer, "{sep}{}={text}", field.name())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a subscriber with [`EscapedFields`] writes for `f`'s events.
    fn logged(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let out = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || out.clone())
            .fmt_fields(EscapedFields)
            .finish();
        tracing::subscriber::with_default(sub, f);
        let b = buf.0.lock().unwrap().clone();
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn a_log_line_never_carries_a_control_character_raw() {
        let path = ".obsidian/snippets/x\n  settings         999 pushed\n\u{1b}[2J.css";
        let out = logged(|| {
            tracing::warn!("settings: {path}: left alone");
            tracing::info!(path, "keyed");
        });
        assert_eq!(out.lines().count(), 2, "{out:?}");
        assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
        assert!(
            out.contains("settings: .obsidian/snippets/x\\n  settings         999 pushed\\n\\u{1b}[2J.css: left alone"),
            "{out:?}"
        );
        assert!(out.contains("keyed path="), "{out:?}");
    }

    fn rec(level: Level, target: &str, args: std::fmt::Arguments<'_>) -> Level {
        level_for(&Record::builder().level(level).target(target).args(args).build())
    }

    #[test]
    fn only_the_known_watch_removal_warning_is_downgraded() {
        let err = "Error { kind: WatchNotFound, paths: [] }";
        assert_eq!(
            rec(
                Level::Warn,
                "notify::inotify",
                format_args!("Unable to remove the path from the watches: {err}")
            ),
            Level::Debug
        );
        assert_eq!(
            rec(Level::Warn, "notify::inotify", format_args!("something else")),
            Level::Warn
        );
        assert_eq!(
            rec(
                Level::Warn,
                "other",
                format_args!("Unable to remove the path from the watches: {err}")
            ),
            Level::Warn
        );
        assert_eq!(
            rec(
                Level::Error,
                "notify::inotify",
                format_args!("Unable to remove the path from the watches: {err}")
            ),
            Level::Error
        );
    }
}
