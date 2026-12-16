//! Waiting on a Mac's main thread for a thread that may need it.

use std::thread::JoinHandle;

use objc2::MainThreadMarker;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};

/// Waits for `thread` while running the main queue. A plain join deadlocks when the thread drops
/// the last reference to a `MainThreadBound`: dispatch2 drops the value on the main queue and
/// waits for it, and the main queue runs only when the main thread does.
pub fn join<T>(_on_main: MainThreadMarker, thread: JoinHandle<T>) -> std::thread::Result<T> {
    // SAFETY: a constant CoreFoundation defines for the life of the process.
    let mode = unsafe { kCFRunLoopDefaultMode };
    while !thread.is_finished() {
        // Returns after each block it runs, or after the timeout to look at the thread again.
        CFRunLoop::run_in_mode(mode, 0.05, true);
    }
    thread.join()
}
