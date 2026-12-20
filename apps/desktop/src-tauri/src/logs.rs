//! Logs to stderr and, once the app knows its data folder, to
//! `<app data>/logs/beacon.log` (on Windows,
//! `%APPDATA%\app.beacon.desktop\logs\beacon.log`), since a release build on
//! Windows has no console to read them from.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use tracing_subscriber::fmt::MakeWriter;

/// Above this size the log is moved to `beacon.old.log` at startup.
const MAX_LOG: u64 = 5 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct LogFile(Arc<Mutex<Option<File>>>);

impl LogFile {
    /// Starts writing to `<dir>/logs/beacon.log`; returns its path.
    pub fn open(&self, dir: &Path) -> io::Result<PathBuf> {
        let logs = dir.join("logs");
        fs::create_dir_all(&logs)?;
        let path = logs.join("beacon.log");
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
            let _ = fs::rename(&path, logs.join("beacon.old.log"));
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        *self.0.lock().unwrap() = Some(file);
        Ok(path)
    }
}

pub struct Tee(Arc<Mutex<Option<File>>>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(buf);
        if let Some(f) = self.0.lock().unwrap().as_mut() {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.0.lock().unwrap().as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = Tee;

    fn make_writer(&'a self) -> Tee {
        Tee(self.0.clone())
    }
}
