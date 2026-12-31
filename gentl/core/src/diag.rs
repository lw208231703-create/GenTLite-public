//! Lightweight level/target logging with zero formatting cost when disabled.

use std::fmt;
use std::io::Write;
use std::sync::{OnceLock, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
        }
    }
}

/// `None` threshold means `off`.
#[derive(Debug, Clone)]
struct Rule {
    prefix: String,
    level: Option<LogLevel>,
}

#[derive(Debug, Clone)]
pub struct Filter {
    default: Option<LogLevel>,
    rules: Vec<Rule>,
}

fn parse_level(s: &str) -> Option<Option<LogLevel>> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Some(None),
        "error" => Some(Some(LogLevel::Error)),
        "warn" => Some(Some(LogLevel::Warn)),
        "info" => Some(Some(LogLevel::Info)),
        "debug" => Some(Some(LogLevel::Debug)),
        _ => None,
    }
}

pub fn parse_filter(spec: &str) -> Filter {
    let mut default = Some(LogLevel::Warn);
    let mut rules = Vec::new();
    for item in spec.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((target, level)) = item.split_once('=') {
            if let Some(level) = parse_level(level) {
                let prefix = target.trim().to_ascii_lowercase();
                rules.push(Rule { prefix, level });
            }
        } else if let Some(level) = parse_level(item) {
            default = level;
        }
    }
    Filter { default, rules }
}

impl Filter {
    fn enabled(&self, target: &str, level: LogLevel) -> bool {
        let target_lower = target.to_ascii_lowercase();
        let threshold = self
            .rules
            .iter()
            .rev()
            .find(|r| {
                r.prefix == "all"
                    || r.prefix == "*"
                    || (!r.prefix.is_empty() && target_lower.starts_with(&r.prefix))
            })
            .map(|r| r.level)
            .unwrap_or(self.default);
        threshold.is_some_and(|max| level <= max)
    }
}

static ENV_FILTER: OnceLock<Filter> = OnceLock::new();
static TEST_FILTER: OnceLock<RwLock<Option<Filter>>> = OnceLock::new();

fn test_filter_cell() -> &'static RwLock<Option<Filter>> {
    TEST_FILTER.get_or_init(|| RwLock::new(None))
}

/// Override `GENTLITE_LOG` for tests. Pass an empty/valid spec; global override
/// applies to all targets until replaced.
pub fn set_filter_for_test(spec: &str) {
    *test_filter_cell().write().unwrap() = Some(parse_filter(spec));
}

pub fn clear_filter_for_test() {
    *test_filter_cell().write().unwrap() = None;
}

pub fn enabled(target: &str, level: LogLevel) -> bool {
    if let Some(f) = &*test_filter_cell().read().unwrap() {
        return f.enabled(target, level);
    }
    ENV_FILTER
        .get_or_init(|| {
            std::env::var("GENTLITE_LOG")
                .map(|s| parse_filter(&s))
                .unwrap_or_else(|_| parse_filter("warn"))
        })
        .enabled(target, level)
}

pub fn emit(level: LogLevel, target: &str, args: fmt::Arguments<'_>) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "[GENTLITE {} {}] {}",
        level.as_str(),
        target,
        args
    );
}

#[macro_export]
macro_rules! diag_log {
    ($level:expr, $target:expr, $($arg:tt)*) => {
        if $crate::diag::enabled($target, $level) {
            $crate::diag::emit($level, $target, format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn default_is_warn_and_target_prefix_rules_apply() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_filter_for_test();
        assert!(enabled("gige-stream", LogLevel::Error));
        assert!(enabled("gige-stream", LogLevel::Warn));
        assert!(!enabled("gige-stream", LogLevel::Info));
        assert!(!enabled("gige-stream", LogLevel::Debug));

        set_filter_for_test("info,gige-stream=debug,u3v=off");
        assert!(enabled("gige-rx", LogLevel::Info));
        assert!(!enabled("gige-rx", LogLevel::Debug));
        assert!(enabled("gige-stream", LogLevel::Debug));
        assert!(!enabled("u3v", LogLevel::Error));

        set_filter_for_test("*=error");
        assert!(enabled("anything", LogLevel::Error));
        assert!(!enabled("anything", LogLevel::Warn));
        clear_filter_for_test();
    }

    #[test]
    fn macro_skips_formatting_when_disabled() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_filter_for_test("error");
        let count = AtomicUsize::new(0);
        crate::diag_log!(LogLevel::Debug, "test", "value={}", {
            count.fetch_add(1, Ordering::SeqCst);
            42
        });
        assert_eq!(count.load(Ordering::SeqCst), 0);
        clear_filter_for_test();
    }
}
