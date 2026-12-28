//! Size-rotated log file: `fucina.log` is always the live file, and
//! `fucina.log.1` … `fucina.log.<keep>` hold the older ones. An unrotated
//! log reached 3.7 GB on giorno between April and December 2026.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 20 * 1024 * 1024;
pub const KEEP: usize = 4;

pub struct RotatingFile {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
    keep: usize,
}

impl RotatingFile {
    pub fn open(path: &Path, max_bytes: u64, keep: usize) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            written,
            max_bytes,
            keep,
        })
    }

    fn numbered(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        let _ = fs::remove_file(self.numbered(self.keep));
        for n in (1..self.keep).rev() {
            let _ = fs::rename(self.numbered(n), self.numbered(n + 1));
        }
        fs::rename(&self.path, self.numbered(1))?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Rotate between records, never inside one: tracing hands over one
        // formatted event per write.
        if self.written > 0 && self.written + buf.len() as u64 > self.max_bytes {
            if let Err(e) = self.rotate() {
                eprintln!("fucina: log rotation failed: {e}");
            }
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fucina-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotates_by_size_and_keeps_a_bounded_set() {
        let dir = fresh_dir("rotate");
        let path = dir.join("fucina.log");
        let mut f = RotatingFile::open(&path, 10, 2).unwrap();
        for i in 0..5 {
            f.write_all(format!("line-{i}-xx\n").as_bytes()).unwrap();
        }
        // Each 10-byte record fills a file, so the newest is live and two
        // older ones are kept; the rest are gone.
        assert_eq!(fs::read_to_string(&path).unwrap(), "line-4-xx\n");
        assert_eq!(
            fs::read_to_string(dir.join("fucina.log.1")).unwrap(),
            "line-3-xx\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("fucina.log.2")).unwrap(),
            "line-2-xx\n"
        );
        assert!(!dir.join("fucina.log.3").exists());
    }

    #[test]
    fn reopening_counts_what_is_already_there() {
        let dir = fresh_dir("reopen");
        let path = dir.join("fucina.log");
        fs::write(&path, "0123456789").unwrap();
        let mut f = RotatingFile::open(&path, 12, 1).unwrap();
        f.write_all(b"abcde\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "abcde\n");
        assert_eq!(
            fs::read_to_string(dir.join("fucina.log.1")).unwrap(),
            "0123456789"
        );
    }
}
