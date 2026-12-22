//! Warnings about the user's files: configs, specs.
//!
//! They go to stderr, except while a session owns the terminal. Printed then,
//! they were wiped by the clear at startup, or landed in the middle of the
//! screen from a background thread (#286). They are held back instead, until
//! the session has a place for them.

use std::sync::Mutex;

struct Notices {
    /// Everything said so far. A config is loaded more than once per session,
    /// and one warning is enough (#218).
    seen: Vec<String>,
    held: Option<Vec<String>>,
}

static NOTICES: Mutex<Notices> = Mutex::new(Notices {
    seen: Vec::new(),
    held: None,
});

fn notices() -> std::sync::MutexGuard<'static, Notices> {
    NOTICES.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn warn(message: String) {
    let mut notices = notices();
    if notices.seen.contains(&message) {
        return;
    }
    match &mut notices.held {
        Some(held) => held.push(message.clone()),
        None => eprintln!("{message}"),
    }
    notices.seen.push(message);
}

/// Keep what comes from here on.
pub fn hold() {
    notices().held.get_or_insert_default();
}

/// What was held back so far.
pub fn take() -> Vec<String> {
    notices()
        .held
        .as_mut()
        .map(std::mem::take)
        .unwrap_or_default()
}

/// Print what was held back, and everything from here on.
pub fn release() {
    let held = notices().held.take();
    for message in held.unwrap_or_default() {
        eprintln!("{message}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn warnings_are_held_and_said_once() {
        super::hold();
        for _ in 0..2 {
            super::warn("is: notice test".into());
        }
        let said = |held: Vec<String>| held.iter().filter(|m| m.contains("notice test")).count();
        assert_eq!(said(super::take()), 1);
        super::warn("is: notice test".into());
        assert_eq!(said(super::take()), 0);
        super::release();
    }
}
