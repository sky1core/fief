#[cfg(target_os = "macos")]
mod codex_claims;
mod frame;
mod pty;
pub mod server;
mod session;
pub mod shell;
pub mod theme;

use std::sync::{Mutex, MutexGuard, PoisonError};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
