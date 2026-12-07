//! A job's log on the daemon, with a size cap.
//!
//! Readers follow a log by byte offset, so the log file is only ever
//! appended to. Once it reaches half the cap it stops growing: output goes
//! to a ring file next to it (`<id>.log.tail`) that keeps the most recent
//! bytes, and when the attempt ends that tail is appended after a line that
//! says how much was cut. A job's log so ends up as its first and its last
//! output, about `max` bytes in all, and the job itself never notices.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The smallest tail kept, even when an earlier attempt already filled the log.
const MIN_TAIL: u64 = 64 * 1024;
/// How far into the tail to look for a line start, so it doesn't begin mid-line.
const LINE_SEARCH: usize = 4096;

pub struct JobLog {
    file: File,
    path: PathBuf,
    /// Bytes in the log file.
    len: u64,
    /// 0 means no cap.
    max: u64,
    tail: Option<Tail>,
}

/// The ring file that holds the newest output once the log is full.
struct Tail {
    file: File,
    path: PathBuf,
    size: u64,
    /// Bytes written to the ring so far.
    written: u64,
    /// Bytes of output that never reached the daemon (see `JobLog::gap`).
    dropped: u64,
}

pub fn tail_path(log: &Path) -> PathBuf {
    let mut p = log.as_os_str().to_owned();
    p.push(".tail");
    PathBuf::from(p)
}

/// Logs hold job output: only their owner may read them (mode 600).
fn private() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

fn mb(n: u64) -> String {
    format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
}

impl JobLog {
    /// Open (or create) the log at `path` for appending. `max` is the cap in
    /// bytes, 0 for none.
    pub fn open(path: &Path, max: u64) -> io::Result<JobLog> {
        let file = private().create(true).append(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(JobLog {
            file,
            path: path.to_path_buf(),
            len,
            max,
            tail: None,
        })
    }

    /// Write job output. Returns how many bytes the log file grew by.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(t) = &mut self.tail {
            t.write(bytes)?;
            return Ok(0);
        }
        let head = self.max / 2;
        if self.max == 0 || self.len + bytes.len() as u64 <= head {
            self.file.write_all(bytes)?;
            self.len += bytes.len() as u64;
            return Ok(bytes.len());
        }
        // This write fills the head: keep what fits, then switch to the tail.
        let fits = head.saturating_sub(self.len) as usize;
        self.file.write_all(&bytes[..fits])?;
        // The tail file exists before the note below reaches the log: after
        // a crash it tells the daemon that the log holds more than the job's
        // output (see `Daemon::load_attempts`).
        let path = tail_path(&self.path);
        let file = private()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        let note = format!(
            "\n[lb] log reached {} (max_log_mb): output is cut here. The job keeps running; its last output follows when it ends.\n",
            mb(self.len + fits as u64)
        );
        self.file.write_all(note.as_bytes())?;
        self.len += (fits + note.len()) as u64;
        let mut t = Tail {
            file,
            path,
            size: self.max.saturating_sub(self.len).max(MIN_TAIL),
            written: 0,
            dropped: 0,
        };
        t.write(&bytes[fits..])?;
        self.tail = Some(t);
        Ok(fits + note.len())
    }

    /// `n` bytes of output are missing here (the host no longer had them
    /// for a restarted daemon): write `note` in their place. Once the log is
    /// cut, the note may itself be cut, so the count of what was cut
    /// includes them.
    pub fn gap(&mut self, n: u64, note: &[u8]) -> io::Result<usize> {
        if let Some(t) = &mut self.tail {
            t.dropped += n;
        }
        self.write(note)
    }

    /// Append the kept tail, if any. Returns how many bytes the log grew by.
    pub fn finish(&mut self) -> io::Result<usize> {
        let Some(mut t) = self.tail.take() else {
            return Ok(0);
        };
        let res = self.append_tail(&mut t);
        let _ = std::fs::remove_file(&t.path);
        res
    }

    fn append_tail(&mut self, t: &mut Tail) -> io::Result<usize> {
        let kept = t.written.min(t.size);
        let mut data = Vec::with_capacity(kept as usize);
        let start = if t.written > t.size {
            t.written % t.size
        } else {
            0
        };
        t.file.seek(SeekFrom::Start(start))?;
        (&mut t.file).take(kept - start).read_to_end(&mut data)?;
        t.file.seek(SeekFrom::Start(0))?;
        (&mut t.file).take(start).read_to_end(&mut data)?;
        let mut skip = 0;
        if t.written > t.size
            && let Some(nl) = data.iter().take(LINE_SEARCH).position(|b| *b == b'\n')
        {
            skip = nl + 1;
        }
        let shown = &data[skip..];
        let cut = t.written - shown.len() as u64 + t.dropped;
        let note = if cut == 0 {
            "[lb] nothing more was cut; the rest of the output:\n".to_string()
        } else {
            format!(
                "[lb] {} of output cut. The last {} follows:\n",
                mb(cut),
                mb(shown.len() as u64)
            )
        };
        self.file.write_all(note.as_bytes())?;
        self.file.write_all(shown)?;
        let mut n = note.len() + shown.len();
        if shown.last().is_some_and(|b| *b != b'\n') {
            self.file.write_all(b"\n")?;
            n += 1;
        }
        self.len += n as u64;
        Ok(n)
    }

    /// Output goes to the tail file now, not the log.
    pub fn tailing(&self) -> bool {
        self.tail.is_some()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Tail {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if bytes.len() as u64 > self.size {
            // Only the last `size` bytes can survive; skip ahead to them.
            let drop = bytes.len() as u64 - self.size;
            self.written += drop;
            bytes = &bytes[drop as usize..];
        }
        while !bytes.is_empty() {
            let pos = self.written % self.size;
            let n = ((self.size - pos) as usize).min(bytes.len());
            self.file.seek(SeekFrom::Start(pos))?;
            self.file.write_all(&bytes[..n])?;
            self.written += n as u64;
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

impl Drop for JobLog {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_with(max: u64, writes: &[&[u8]]) -> (Vec<u8>, u64, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.log");
        let mut grew = 0u64;
        {
            let mut l = JobLog::open(&path, max).unwrap();
            for w in writes {
                grew += l.write(w).unwrap() as u64;
            }
            grew += l.finish().unwrap() as u64;
        }
        assert!(!tail_path(&path).exists(), "tail file removed");
        (std::fs::read(&path).unwrap(), grew, dir)
    }

    #[test]
    fn no_cap_writes_everything() {
        let (data, grew, _d) = log_with(0, &[b"a\n", b"b\n"]);
        assert_eq!(data, b"a\nb\n");
        assert_eq!(grew, 4);
    }

    #[test]
    fn under_the_cap_nothing_changes() {
        let (data, grew, _d) = log_with(1 << 20, &[&b"hello\n"[..]; 3]);
        assert_eq!(data, b"hello\nhello\nhello\n");
        assert_eq!(grew, 18);
    }

    #[test]
    fn keeps_the_start_and_the_end() {
        let max = 256 * 1024;
        let lines: Vec<Vec<u8>> = (0..100_000)
            .map(|i| format!("line {i}\n").into_bytes())
            .collect();
        let refs: Vec<&[u8]> = lines.iter().map(|l| l.as_slice()).collect();
        let (data, grew, _d) = log_with(max, &refs);
        assert_eq!(grew, data.len() as u64, "log_len matches the file");
        let text = String::from_utf8(data).unwrap();
        assert!(text.starts_with("line 0\nline 1\n"));
        assert!(
            text.ends_with("line 99998\nline 99999\n"),
            "{}",
            &text[text.len() - 50..]
        );
        assert!(text.contains("output is cut here"));
        assert!(text.contains("of output cut. The last"));
        assert!(!text.contains("line 50000\n"), "the middle is gone");
        assert!(text.len() as u64 <= max + 1024, "{} bytes", text.len());
        // The tail starts on a line of its own.
        let tail = text.split("follows:\n").last().unwrap();
        assert!(tail.starts_with("line "), "{}", &tail[..20]);
    }

    #[test]
    fn one_huge_write_and_a_short_tail() {
        let max = 200 * 1024;
        let big = vec![b'x'; 1 << 20];
        let (data, _, _d) = log_with(max, &[&big, b"\nlast line\n"]);
        let text = String::from_utf8(data).unwrap();
        assert!(text.ends_with("last line\n"));
        assert!(text.len() as u64 <= max + 1024);
        // Output just past the head that fits in the tail is kept whole.
        let (data, _, _d) = log_with(max, &[&vec![b'y'; 100 * 1024 + 10]]);
        let text = String::from_utf8(data).unwrap();
        assert!(text.contains("nothing more was cut"));
        assert_eq!(text.matches('y').count(), 100 * 1024 + 10);
    }

    #[test]
    fn a_gap_after_the_cut_counts_as_cut() {
        let max = 200 * 1024;
        let note = b"[lb] gap\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.log");
        let mut l = JobLog::open(&path, max).unwrap();
        // Before the cut, the note is kept like output.
        l.gap(5, note).unwrap();
        l.write(&vec![b'a'; 150 * 1024]).unwrap();
        // After it, a short tail keeps the note and counts the gap.
        l.gap(1 << 20, note).unwrap();
        l.write(b"end\n").unwrap();
        l.finish().unwrap();
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(text.starts_with("[lb] gap\naaa"), "{}", &text[..20]);
        assert!(text.contains("[lb] 1.0 MB of output cut"), "{text:.200}");
        assert!(text.ends_with("[lb] gap\nend\n"));
    }

    #[cfg(unix)]
    #[test]
    fn log_and_tail_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.log");
        let mut l = JobLog::open(&path, 128 * 1024).unwrap();
        l.write(&vec![b'z'; 100 * 1024]).unwrap();
        for p in [&path, &tail_path(&path)] {
            let mode = std::fs::metadata(p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", p.display());
        }
    }

    #[test]
    fn a_retry_on_a_full_log_keeps_a_small_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.log");
        let max = 256 * 1024;
        for attempt in 0..3 {
            let mut l = JobLog::open(&path, max).unwrap();
            for _ in 0..10_000 {
                l.write(format!("attempt {attempt} xxxxxxxxxxxxxxxxxxxxxxxxxxx\n").as_bytes())
                    .unwrap();
            }
            drop(l); // finishes on drop
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("attempt 2 xxxxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        assert!(
            text.len() as u64 <= max + 3 * MIN_TAIL + 4096,
            "{}",
            text.len()
        );
    }
}
