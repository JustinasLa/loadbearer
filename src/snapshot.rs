//! `--here`: a snapshot of the submitter's git working tree.
//!
//! The snapshot is a commit with no parent whose tree is the working tree as
//! `git add -A` sees it: tracked files with their uncommitted changes plus
//! untracked files that aren't ignored. It is built with a temporary index
//! file, so the user's index, stash, branches and refs are left alone (only
//! loose objects are added to the object store, as `git add` would).
//!
//! The commit's author, committer and dates are fixed, so the same tree
//! always gives the same commit id: the daemon and the hosts keep snapshots
//! by that id and reuse them.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Largest snapshot pack lb sends (also the daemon's upload limit).
pub const MAX_SNAPSHOT: u64 = 256 * 1024 * 1024;

pub struct Snapshot {
    /// The snapshot commit's id.
    pub commit: String,
    /// A git pack with every object the commit needs.
    pub pack: Vec<u8>,
    /// Where `dir` is inside the repository ("" at the top), with a `/` at the end.
    pub prefix: String,
    /// The repository's top directory.
    pub top: PathBuf,
}

/// A working-tree snapshot commit before packing, so callers can check if the
/// daemon already has it before spending CPU running `git pack-objects`.
pub struct Prepared {
    /// The snapshot commit's id.
    pub commit: String,
    /// Where `dir` is inside the repository ("" at the top), with a `/` at the end.
    pub prefix: String,
    /// The repository's top directory.
    pub top: PathBuf,
}

/// A snapshot commit and pack id: 40 or 64 lowercase hex digits.
pub fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn git(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    input: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    if let Some(data) = input {
        let mut stdin = child.stdin.take().expect("piped");
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {} failed: {}", args[0], err.trim()));
    }
    Ok(out.stdout)
}

fn text(b: Vec<u8>) -> String {
    String::from_utf8_lossy(&b).trim().to_string()
}

/// Removes the temporary index file when dropped.
struct TempIndex(PathBuf);

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

/// Build the snapshot commit for the working tree containing `dir` without
/// packing it yet.
pub fn prepare(dir: &Path) -> Result<Prepared, String> {
    // Combine three rev-parse queries into one git process.
    let raw = git(
        dir,
        &[
            "rev-parse",
            "--show-toplevel",
            "--show-prefix",
            "--path-format=absolute",
            "--git-path",
            "index",
        ],
        &[],
        None,
    )
    .map_err(|_| {
        format!(
            "--here needs a git repository, and {} is not inside one.\nFix: run lb from your project's directory, `git init` it, or use --repo URL --rev REV.",
            dir.display()
        )
    })?;
    let info = String::from_utf8_lossy(&raw);
    let mut lines = info.split('\n').map(|l| l.trim_end_matches('\r'));
    let top = PathBuf::from(lines.next().unwrap_or(""));
    let prefix = lines.next().unwrap_or("").to_string();
    let real_index = PathBuf::from(lines.next().unwrap_or(""));
    if top.as_os_str().is_empty() || real_index.as_os_str().is_empty() {
        return Err(format!("unexpected git rev-parse output: {info:?}"));
    }
    let head = git(&top, &["rev-parse", "-q", "--verify", "HEAD"], &[], None)
        .map(text)
        .unwrap_or_default();

    // Start from a copy of the real index so `git add` can trust its stat
    // data instead of hashing every file again.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = TempIndex(std::env::temp_dir().join(format!(
        "lb-index-{}-{}-{seq}",
        std::process::id(),
        crate::api::now_ms()
    )));
    let _ = std::fs::copy(&real_index, &tmp.0);
    let index = tmp.0.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", index.as_str())];
    git(
        &top,
        &["-c", "advice.addEmbeddedRepo=false", "add", "-A", "--", "."],
        &env,
        None,
    )?;
    let tree = text(git(&top, &["write-tree"], &env, None)?);
    drop(tmp);

    let msg = match head.as_str() {
        "" => "lb snapshot of a working tree with no commits\n".to_string(),
        h => format!("lb snapshot of {h} plus uncommitted changes\n"),
    };
    let fixed = [
        ("GIT_AUTHOR_NAME", "lb"),
        ("GIT_AUTHOR_EMAIL", "lb@localhost"),
        ("GIT_AUTHOR_DATE", "946684800 +0000"),
        ("GIT_COMMITTER_NAME", "lb"),
        ("GIT_COMMITTER_EMAIL", "lb@localhost"),
        ("GIT_COMMITTER_DATE", "946684800 +0000"),
    ];
    let commit = text(git(
        &top,
        &["commit-tree", "--no-gpg-sign", &tree, "-m", msg.trim_end()],
        &fixed,
        None,
    )?);
    if !is_commit_id(&commit) {
        return Err(format!("git commit-tree gave {commit:?}"));
    }
    Ok(Prepared {
        commit,
        prefix,
        top,
    })
}

/// Pack `commit` from `top`. When `base` is given (a commit whose tree the
/// receiver already has), only the objects not in `base`'s tree are packed.
/// `--window=0` + `pack.compression=1` skips expensive cross-file delta search
/// and makes every packed object standalone (no `--fix-thin` needed).
pub fn pack(top: &Path, commit: &str, base: Option<&str>) -> Result<Vec<u8>, String> {
    let revs = match base {
        Some(b) => format!("{commit}\n^{b}^{{tree}}\n"),
        None => format!("{commit}\n"),
    };
    let pack = git(
        top,
        &[
            "-c",
            "pack.compression=1",
            "pack-objects",
            "--stdout",
            "-q",
            "--revs",
            "--window=0",
        ],
        &[],
        Some(revs.as_bytes()),
    )?;
    if pack.len() as u64 > MAX_SNAPSHOT {
        return Err(format!(
            "the snapshot is {} MB compressed, over the {} MB limit for --here.\nFix: add large files to .gitignore, or commit and push them and use --repo URL --rev REV.",
            pack.len() >> 20,
            MAX_SNAPSHOT >> 20
        ));
    }
    Ok(pack)
}

/// Snapshot the working tree of the git repository that contains `dir`.
pub fn take(dir: &Path) -> Result<Snapshot, String> {
    let p = prepare(dir)?;
    let pack = pack(&p.top, &p.commit, None)?;
    Ok(Snapshot {
        commit: p.commit,
        pack,
        prefix: p.prefix,
        top: p.top,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn repo(dir: &Path) {
        let run = |args: &[&str]| {
            let st = Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(st.status.success(), "{st:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.join("tracked.txt"), "committed\n").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/staged.txt"), "staged\n").unwrap();
        run(&["add", ".gitignore", "tracked.txt"]);
        run(&["commit", "-qm", "one"]);
        run(&["add", "sub/staged.txt"]);
        std::fs::write(dir.join("tracked.txt"), "changed\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "new\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "secret\n").unwrap();
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        text(git(dir, args, &[], None).unwrap())
    }

    #[test]
    fn snapshot_has_the_working_tree_and_leaves_the_repo_alone() {
        let d = tempfile::tempdir().unwrap();
        repo(d.path());
        let status = git_out(d.path(), &["status", "--porcelain"]);
        let head = git_out(d.path(), &["rev-parse", "HEAD"]);
        let refs = git_out(d.path(), &["for-each-ref"]);

        let s = take(&d.path().join("sub")).unwrap();
        assert!(is_commit_id(&s.commit));
        assert_eq!(s.prefix, "sub/");
        assert!(s.pack.starts_with(b"PACK"));
        let files = git_out(d.path(), &["ls-tree", "-r", "--name-only", &s.commit]);
        assert_eq!(
            files.lines().collect::<Vec<_>>(),
            [
                ".gitignore",
                "sub/staged.txt",
                "tracked.txt",
                "untracked.txt"
            ]
        );
        let tracked = git_out(d.path(), &["show", &format!("{}:tracked.txt", s.commit)]);
        assert_eq!(tracked, "changed");
        // Index, HEAD and refs are as they were; no stash.
        assert_eq!(git_out(d.path(), &["status", "--porcelain"]), status);
        assert_eq!(git_out(d.path(), &["rev-parse", "HEAD"]), head);
        assert_eq!(git_out(d.path(), &["for-each-ref"]), refs);
        // The same tree gives the same snapshot.
        assert_eq!(take(d.path()).unwrap().commit, s.commit);
        std::fs::write(d.path().join("untracked.txt"), "newer\n").unwrap();
        assert_ne!(take(d.path()).unwrap().commit, s.commit);
    }

    #[test]
    fn outside_a_repo_is_a_clear_error() {
        let d = tempfile::tempdir().unwrap();
        let e = take(d.path()).err().unwrap();
        assert!(e.contains("needs a git repository"), "{e}");
    }
}
