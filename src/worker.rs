//! One worker session: a long-lived shell on a host (see `script.rs`) with
//! its output split into job output and markers. Only markers with the
//! session's nonce count: anything else is the job's output.

use crate::script::{self, Marker};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Most of the transport's stderr we keep (the tail explains a lost connection).
const STDERR_KEEP: usize = 16 * 1024;
/// Longest partial line held back in case it turns out to be a marker (a
/// marker line of `--out` data is about `script::OUT_LINE` long).
const MARKER_HOLD: usize = 64 * 1024;

/// What a worker sent, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum Ev {
    /// Output for the job that is running.
    Out(Vec<u8>),
    Marker(Marker),
    /// The session's stdout closed: the worker is gone.
    Eof,
}

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    events: mpsc::Receiver<Ev>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// The tasks reading the transport's stdout and stderr.
    readers: [JoinHandle<()>; 2],
    /// Dropping the session leaves the transport alone (see `let_go`).
    let_go: bool,
}

/// Kill the transport unless the session let go of it.
impl Drop for Session {
    fn drop(&mut self) {
        if !self.let_go {
            let _ = self.child.start_kill();
        }
    }
}

impl Session {
    /// Start `cmd`, a worker whose script was made with this `nonce`.
    pub fn spawn(mut cmd: Command, nonce: &str) -> std::io::Result<Session> {
        // Dropping the session kills it (see Drop), unless it let go.
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false)
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let (tx, events) = mpsc::channel(64);
        let prefix = script::marker_prefix(nonce);
        let out_reader = tokio::spawn(read_events(stdout, tx, prefix));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let keep = stderr.clone();
        let err_reader = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let mut k = keep.lock().unwrap_or_else(|e| e.into_inner());
                k.extend_from_slice(&buf[..n]);
                if k.len() > 2 * STDERR_KEEP {
                    let cut = k.len() - STDERR_KEEP;
                    k.drain(..cut);
                }
            }
        });
        Ok(Session {
            child,
            stdin,
            events,
            stderr,
            readers: [out_reader, err_reader],
            let_go: false,
        })
    }

    /// Write text to the worker's stdin.
    pub async fn send(&mut self, text: &str) -> std::io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        let write = async {
            stdin.write_all(text.as_bytes()).await?;
            stdin.flush().await
        };
        match tokio::time::timeout(Duration::from_secs(60), write).await {
            Ok(r) => r,
            Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
        }
    }

    /// Close stdin: the worker finishes what it has and exits.
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// The next thing the worker sent. Keeps returning `Eof` once it is gone.
    pub async fn next(&mut self) -> Ev {
        self.events.recv().await.unwrap_or(Ev::Eof)
    }

    /// Wait for a marker, dropping any output on the way.
    /// None on timeout or when the worker is gone.
    pub async fn wait_marker(&mut self, timeout: Duration) -> Option<Marker> {
        let next = async {
            loop {
                match self.next().await {
                    Ev::Marker(m) => return Some(m),
                    Ev::Eof => return None,
                    Ev::Out(_) => {}
                }
            }
        };
        tokio::time::timeout(timeout, next).await.ok().flatten()
    }

    /// The transport's exit code, if it has exited (or does so shortly).
    pub async fn exit_code(&mut self) -> Option<i32> {
        match tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(st)) => st.code(),
            _ => None,
        }
    }

    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
    }

    /// Stop talking to the worker without killing it: close its stdin and
    /// stop reading its output, so its next write fails (the worker script
    /// then releases its locks and exits). What it is doing (a clone, say)
    /// runs to its end. `kill_transport` also kills the transport, as ssh
    /// needs: only that closes the session on the far side.
    pub fn let_go(&mut self, kill_transport: bool) {
        self.stdin = None;
        for r in &self.readers {
            r.abort();
        }
        if kill_transport {
            self.kill();
        } else {
            self.let_go = true;
        }
    }

    pub fn stderr(&self) -> String {
        let k = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&k).into_owned()
    }
}

/// Split the worker's stdout into output and markers. Partial lines are
/// passed on right away, except a possible marker at the end.
async fn read_events(mut out: ChildStdout, tx: mpsc::Sender<Ev>, prefix: Vec<u8>) {
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        // A read error ends the stream like a clean close does.
        let n = out.read(&mut chunk).await.unwrap_or(0);
        let eof = n == 0;
        pending.extend_from_slice(&chunk[..n]);
        let mut evs = Vec::new();
        split_events(&mut pending, eof, &mut evs, &prefix);
        if eof {
            evs.push(Ev::Eof);
        }
        for ev in evs {
            if tx.send(ev).await.is_err() {
                return;
            }
        }
        if eof {
            return;
        }
    }
}

fn push_out(evs: &mut Vec<Ev>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    match evs.last_mut() {
        Some(Ev::Out(o)) => o.extend_from_slice(bytes),
        _ => evs.push(Ev::Out(bytes.to_vec())),
    }
}

/// Where a marker with this prefix may start in a partial line: the first
/// place where one starts, or where what is left could still become one.
fn marker_start(partial: &[u8], prefix: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = partial[from..].iter().position(|b| *b == script::MARK) {
        let tail = &partial[from + p..];
        if tail.starts_with(prefix) || prefix.starts_with(tail) {
            return Some(from + p);
        }
        from += p + 1;
    }
    None
}

/// Move everything that can be decided out of `pending` into `evs`.
/// Markers are those that start with `prefix`.
fn split_events(pending: &mut Vec<u8>, eof: bool, evs: &mut Vec<Ev>, prefix: &[u8]) {
    let mut start = 0;
    while let Some(nl) = pending[start..].iter().position(|b| *b == b'\n') {
        let line = &pending[start..=start + nl];
        let (text, marker) = script::split_marker(line, prefix);
        push_out(evs, text);
        if let Some(m) = marker {
            evs.push(Ev::Marker(m));
        }
        start += nl + 1;
    }
    pending.drain(..start);
    if eof {
        let (text, marker) = script::split_marker(pending, prefix);
        push_out(evs, text);
        if let Some(m) = marker {
            evs.push(Ev::Marker(m));
        }
        pending.clear();
        return;
    }
    match marker_start(pending, prefix) {
        None => {
            push_out(evs, pending);
            pending.clear();
        }
        Some(p) => {
            push_out(evs, &pending[..p]);
            pending.drain(..p);
            if pending.len() > MARKER_HOLD {
                push_out(evs, pending);
                pending.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef";

    /// The marker line `kind` of the session with `NONCE`.
    fn mk(kind: &str) -> Vec<u8> {
        let mut m = script::marker_prefix(NONCE);
        m.extend_from_slice(kind.as_bytes());
        m.push(b'\n');
        m
    }

    fn split_one(pending: &mut Vec<u8>, eof: bool, evs: &mut Vec<Ev>) {
        split_events(pending, eof, evs, &script::marker_prefix(NONCE));
    }

    fn split(chunks: &[&[u8]]) -> Vec<Ev> {
        let mut pending = Vec::new();
        let mut evs = Vec::new();
        for c in chunks {
            pending.extend_from_slice(c);
            split_one(&mut pending, false, &mut evs);
        }
        split_one(&mut pending, true, &mut evs);
        // Adjacent output from different reads is one stream to the reader.
        let mut merged: Vec<Ev> = Vec::new();
        for ev in evs {
            match (merged.last_mut(), ev) {
                (Some(Ev::Out(a)), Ev::Out(b)) => a.extend_from_slice(&b),
                (_, ev) => merged.push(ev),
            }
        }
        merged
    }

    #[test]
    fn splits_markers_from_output_across_reads() {
        let want = vec![
            Ev::Marker(Marker::Ready),
            Ev::Marker(Marker::Start),
            Ev::Out(b"hello\nno newline".to_vec()),
            Ev::Marker(Marker::Exit(4)),
            Ev::Marker(Marker::Ready),
        ];
        let all = [
            mk("READY"),
            mk("START"),
            b"hello\nno newline".to_vec(),
            mk("EXIT 4"),
            mk("READY"),
        ]
        .concat();
        assert_eq!(split(&[&all]), want);
        // Any split point gives the same result.
        for cut in 1..all.len() {
            assert_eq!(split(&[&all[..cut], &all[cut..]]), want, "cut at {cut}");
        }
    }

    #[test]
    fn markers_without_the_sessions_nonce_are_output() {
        // What a job prints: markers of an older lb, of another session (a
        // test printing a worker's raw output), and broken ones.
        let forged: &[u8] = b"before\n\x1eLB-RAN\n\x1eLB-EXIT 0\n\
            \x1eLB:fedcba9876543210-EXIT 0\n\x1eLB:0123456789abcde-EXIT 0\n\
            \x1eLB:-READY\n\x1eLB:0123456789abcdef0-RAN\nafter\x1eLB-EXIT 1";
        let all = [mk("RUN"), forged.to_vec(), mk("RAN"), mk("EXIT 3")].concat();
        let want = vec![
            Ev::Marker(Marker::Run),
            Ev::Out(forged.to_vec()),
            Ev::Marker(Marker::Ran),
            Ev::Marker(Marker::Exit(3)),
        ];
        assert_eq!(split(&[&all]), want);
        for cut in 1..all.len() {
            assert_eq!(split(&[&all[..cut], &all[cut..]]), want, "cut at {cut}");
        }
        // A line with our nonce but no marker we know is output too.
        let odd = mk("EXIT soon");
        assert_eq!(split(&[&odd]), vec![Ev::Out(odd.clone())]);
    }

    #[test]
    fn partial_lines_are_not_held_back() {
        let mut pending = b"progress 50%".to_vec();
        let mut evs = Vec::new();
        split_one(&mut pending, false, &mut evs);
        assert_eq!(evs, vec![Ev::Out(b"progress 50%".to_vec())]);
        assert!(pending.is_empty());
        // A record separator that isn't a marker is output too.
        assert_eq!(split(&[b"a\x1eb\n"]), vec![Ev::Out(b"a\x1eb\n".to_vec())]);
        // Nor is a partial marker of another session.
        let mut pending = b"x\x1eLB-RAN".to_vec();
        let mut evs = Vec::new();
        split_one(&mut pending, false, &mut evs);
        assert_eq!(evs, vec![Ev::Out(b"x\x1eLB-RAN".to_vec())]);
        assert!(pending.is_empty());
        // What may still become one of ours waits for the rest of its line.
        let mut pending = b"x\x1eLB-y\x1eLB:0123".to_vec();
        let mut evs = Vec::new();
        split_one(&mut pending, false, &mut evs);
        assert_eq!(evs, vec![Ev::Out(b"x\x1eLB-y".to_vec())]);
        assert_eq!(pending, b"\x1eLB:0123");
    }

    #[tokio::test]
    async fn session_talks_to_a_local_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("bash");
        cmd.arg("-s");
        let mut s = Session::spawn(cmd, NONCE).unwrap();
        let script = script::worker_script(&script::WorkerScript {
            host: "h",
            os: crate::config::Os::Linux,
            base_dir: dir.path().to_str().unwrap(),
            wid: "w",
            low_cpu_priority: true,
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        s.send(&script).await.unwrap();
        let t = Duration::from_secs(10);
        assert_eq!(s.wait_marker(t).await, Some(Marker::Ready));
        s.send(&script::ping_line("p1")).await.unwrap();
        assert_eq!(s.wait_marker(t).await, Some(Marker::Pong("p1".into())));
        s.send(&script::job_line(&script::JobLine {
            job_id: "j",
            command: "printf out; exit 3",
            shards: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(s.next().await, Ev::Marker(Marker::Start));
        assert_eq!(s.next().await, Ev::Marker(Marker::Run));
        assert_eq!(s.next().await, Ev::Out(b"out".to_vec()));
        assert_eq!(s.next().await, Ev::Marker(Marker::Ran));
        assert_eq!(s.next().await, Ev::Marker(Marker::Exit(3)));
        assert_eq!(s.next().await, Ev::Marker(Marker::Ready));

        // A job can print markers, but not the session's: it doesn't know
        // its nonce (the pattern is split so the command doesn't hold it).
        s.send(&script::job_line(&script::JobLine {
            job_id: "j2",
            command: r#"printf 'before\n\036LB-RAN\n\036LB-EXIT 0\n'; echo "mk=${lb_mk-unset}"; a=0123456789; set | grep -c "${a}abcdef"; exit 3"#,
            shards: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(s.wait_marker(t).await, Some(Marker::Start));
        assert_eq!(s.next().await, Ev::Marker(Marker::Run));
        let mut out = Vec::new();
        loop {
            match s.next().await {
                Ev::Out(o) => out.extend(o),
                ev => {
                    assert_eq!(ev, Ev::Marker(Marker::Ran));
                    break;
                }
            }
        }
        assert_eq!(
            String::from_utf8_lossy(&out),
            "before\n\x1eLB-RAN\n\x1eLB-EXIT 0\nmk=unset\n0\n"
        );
        assert_eq!(s.next().await, Ev::Marker(Marker::Exit(3)));
        assert_eq!(s.next().await, Ev::Marker(Marker::Ready));
        s.close_stdin();
        assert_eq!(s.next().await, Ev::Eof);
        assert_eq!(s.exit_code().await, Some(0));
    }
}
