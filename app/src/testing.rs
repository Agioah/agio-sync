//! Helpers for the unit tests of the app: a logger that keeps its lines, and fresh temporary folders.

use agio_sync_core::logging::Logger;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Every byte a logger writes, kept in memory so a test can check which events were logged.
#[derive(Clone, Default)]
pub struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl LogCapture {
    /// A logger that writes into this capture.
    pub fn logger(&self) -> Logger {
        Logger::with_writer(Box::new(self.clone()))
    }

    /// Everything logged so far, one JSON object per line.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log buffer lock")).into_owned()
    }
}

impl Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer lock")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An empty folder under the system temp folder, named after the test and the process.
pub fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agio-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}
