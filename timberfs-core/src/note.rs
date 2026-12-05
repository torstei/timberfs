//! What the tool says on stderr: warnings (something may be WRONG), which
//! always print, and notes (progress, summaries), which the global --quiet
//! suppresses.
//!
//! A caller that must not print collects both with [`capture`] instead.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

static QUIET: AtomicBool = AtomicBool::new(false);

pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

pub fn quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Warning,
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: Level,
    pub message: String,
}

thread_local! {
    static CAPTURED: RefCell<Option<Vec<Notice>>> = const { RefCell::new(None) };
}

/// Puts back the enclosing scope, on unwind too.
struct Scope(Option<Vec<Notice>>);

impl Drop for Scope {
    fn drop(&mut self) {
        CAPTURED.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// Run `f`, returning what it would have printed instead of printing it.
/// Covers this thread only. --quiet does not apply: the caller decides what
/// to show.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<Notice>) {
    let _scope = Scope(CAPTURED.with(|c| c.borrow_mut().replace(Vec::new())));
    let result = f();
    let notices = CAPTURED.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (result, notices)
}

/// The one way out for `warning!` and `note!`.
pub fn emit(level: Level, message: std::fmt::Arguments) {
    CAPTURED.with(|c| match c.borrow_mut().as_mut() {
        Some(held) => held.push(Notice {
            level,
            message: message.to_string(),
        }),
        None => {
            if level == Level::Warning || !quiet() {
                eprintln!("{message}");
            }
        }
    });
}

/// Something may be wrong: printed even under --quiet.
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => {
        $crate::note::emit($crate::note::Level::Warning, format_args!($($arg)*))
    };
}

/// Informational: suppressed by --quiet.
#[macro_export]
macro_rules! note {
    ($($arg:tt)*) => {
        $crate::note::emit($crate::note::Level::Note, format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_returns_what_was_said_and_nests() {
        let (inner, outer) = capture(|| {
            crate::warning!("a {}", 1);
            let ((), inner) = capture(|| crate::note!("b"));
            crate::warning!("c");
            inner
        });
        let said = |n: &[Notice]| -> Vec<(Level, String)> {
            n.iter().map(|n| (n.level, n.message.clone())).collect()
        };
        assert_eq!(said(&inner), [(Level::Note, "b".to_string())]);
        assert_eq!(
            said(&outer),
            [
                (Level::Warning, "a 1".to_string()),
                (Level::Warning, "c".to_string())
            ]
        );
    }
}
