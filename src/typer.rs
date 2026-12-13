//! Simulating keystrokes (Ctrl+C / Ctrl+V for copy-paste, Alt tap for focus).
//! While we simulate, `SUPPRESS` hides our own injected keys from our
//! listener so we never react to ourselves.

use rdev::{simulate, EventType, Key};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub static SUPPRESS: AtomicBool = AtomicBool::new(false);

/// Run `f` with our own simulated keys ignored by the listener.
pub fn suppressed<F: FnOnce()>(f: F) {
    SUPPRESS.store(true, Ordering::Relaxed);
    f();
    // Give the OS time to deliver the injected events before unsuppressing.
    std::thread::sleep(Duration::from_millis(45));
    SUPPRESS.store(false, Ordering::Relaxed);
}

fn press(k: Key) {
    let _ = simulate(&EventType::KeyPress(k));
}
fn release(k: Key) {
    let _ = simulate(&EventType::KeyRelease(k));
}

/// Press and release Alt alone. Windows treats a lone Alt tap as
/// "input happened", which lets us legally call SetForegroundWindow.
pub fn alt_tap() {
    press(Key::Alt);
    release(Key::Alt);
}

/// Ctrl + key (e.g. Ctrl+C / Ctrl+V).
pub fn ctrl_key(k: Key) {
    press(Key::ControlLeft);
    press(k);
    release(k);
    release(Key::ControlLeft);
}
