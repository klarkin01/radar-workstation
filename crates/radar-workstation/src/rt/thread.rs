//! Named threads with an explicit stack (ADR-0036 §3). Every pipeline thread is
//! spawned here, so its name and stack size are set in one place.

use std::io;
use std::thread::{Builder, JoinHandle, Scope, ScopedJoinHandle};

use super::THREAD_STACK_BYTES;

/// Linux truncates thread names longer than this (ADR-0036 §3).
const MAX_THREAD_NAME: usize = 15;

fn builder(name: &'static str) -> Builder {
    debug_assert!(name.len() <= MAX_THREAD_NAME, "thread name {name:?} is over {MAX_THREAD_NAME} bytes");
    Builder::new().name(name.to_owned()).stack_size(THREAD_STACK_BYTES)
}

/// Spawns a named thread with [`THREAD_STACK_BYTES`] of stack.
pub fn spawn<T: Send + 'static>(
    name: &'static str,
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    builder(name).spawn(f)
}

/// Spawns a named thread inside `scope`, with [`THREAD_STACK_BYTES`] of stack.
pub fn spawn_scoped<'s, 'e, T: Send + 's>(
    scope: &'s Scope<'s, 'e>,
    name: &'static str,
    f: impl FnOnce() -> T + Send + 's,
) -> io::Result<ScopedJoinHandle<'s, T>> {
    builder(name).spawn_scoped(scope, f)
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn spawn_names_the_thread() {
        let name = spawn("rw-test", || thread::current().name().map(str::to_owned)).unwrap().join().unwrap();
        assert_eq!(name.as_deref(), Some("rw-test"));
        let scoped = thread::scope(|s| {
            spawn_scoped(s, "rw-test-scoped", || thread::current().name().map(str::to_owned))
                .unwrap()
                .join()
                .unwrap()
        });
        assert_eq!(scoped.as_deref(), Some("rw-test-scoped"));
    }
}
