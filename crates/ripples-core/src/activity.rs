//! What the main thread is doing, readable from a watchdog thread.

use std::sync::Mutex;

static CURRENT: Mutex<String> = Mutex::new(String::new());

pub fn set(what: impl Into<String>) {
    if let Ok(mut c) = CURRENT.lock() {
        *c = what.into();
    }
}

pub fn get() -> String {
    CURRENT.lock().map(|c| c.clone()).unwrap_or_default()
}
