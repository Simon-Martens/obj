//! Atomic buffered file writer for CLI `-o/--output` and TUI JSON export.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Buffered file writer targeting a sibling temporary file and atomically renaming on `commit`.
///
/// Dropping an uncommitted `AtomicFileWriter` removes the temporary file so failed or cancelled
/// exports never leave truncated JSON behind.
pub struct AtomicFileWriter {
    target: PathBuf,
    temp: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes_written: u64,
    committed: bool,
}

impl AtomicFileWriter {
    pub fn create(target: &Path) -> io::Result<Self> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        for _ in 0..16 {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".obj-export.{}.{n}.tmp", std::process::id()));
            if temp == target {
                continue;
            }
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(f) => {
                    return Ok(Self {
                        target: target.to_owned(),
                        temp,
                        writer: Some(BufWriter::with_capacity(64 * 1024, f)),
                        bytes_written: 0,
                        committed: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "export temporary name collision",
        ))
    }
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
    pub fn commit(mut self) -> io::Result<u64> {
        let mut writer = self.writer.take().expect("active writer");
        writer.flush()?;
        drop(writer);
        fs::rename(&self.temp, &self.target)?;
        self.committed = true;
        Ok(self.bytes_written())
    }
}
impl Write for AtomicFileWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.writer.as_mut().expect("active writer").write(bytes)?;
        self.bytes_written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().expect("active writer").flush()
    }
}
impl Drop for AtomicFileWriter {
    fn drop(&mut self) {
        if !self.committed {
            drop(self.writer.take());
            let _ = fs::remove_file(&self.temp);
        }
    }
}
#[cfg(test)]
#[path = "export_io.test.rs"]
mod tests;
