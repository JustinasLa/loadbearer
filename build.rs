//! Embeds the git commit lb is built from, so `lb --version`, `lb doctor`
//! and the daemon's `/health` can tell two builds of the same version apart.
//!
//! Sets `LB_BUILD` (the short commit hash, with `-dirty` when tracked files
//! had changes; empty when unknown) and `LB_VERSION` (`0.1.0 (aa957c7)`, or
//! just `0.1.0`). Outside a git checkout of this crate, a crates.io tarball
//! still names its commit in `.cargo_vcs_info.json`; with neither (no git
//! installed, say) the build is unknown. `LB_BUILD=...` in the build's
//! environment sets it by hand.

use std::path::Path;
use std::process::Command;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let dir = Path::new(&dir);
    println!("cargo:rerun-if-env-changed=LB_BUILD");
    // A changed source file can make the tree dirty (or clean again).
    for p in ["src", "Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={p}");
    }
    let build = match std::env::var("LB_BUILD") {
        Ok(b) => b.trim().to_string(),
        Err(_) => git_build(dir)
            .or_else(|| vcs_info_build(dir))
            .unwrap_or_default(),
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    println!("cargo:rustc-env=LB_BUILD={build}");
    if build.is_empty() {
        println!("cargo:rustc-env=LB_VERSION={version}");
    } else {
        println!("cargo:rustc-env=LB_VERSION={version} ({build})");
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `aa957c7` or `aa957c7-dirty`, when `dir` is the top of a git checkout.
fn git_build(dir: &Path) -> Option<String> {
    // Only this crate's own repo: a tarball unpacked inside some other
    // checkout must not take that one's commit.
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same(Path::new(&top), dir) {
        return None;
    }
    // Rebuild when HEAD moves: HEAD itself (a checkout), the branch it
    // points to (a commit), and packed-refs (where the branch may live).
    // `--git-path` finds them in a worktree too, where `.git` is a file.
    let mut watch = vec!["HEAD".to_string(), "packed-refs".to_string()];
    if let Some(r) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        watch.push(r);
    }
    for w in &watch {
        if let Some(p) = git(dir, &["rev-parse", "--git-path", w]) {
            let p = dir.join(p);
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    }
    let hash = git(dir, &["rev-parse", "--short=7", "HEAD"])?;
    if hash.is_empty() {
        return None;
    }
    let dirty = git(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ],
    )
    .is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{hash}-dirty") } else { hash })
}

/// The commit `cargo package` recorded in a crates.io tarball.
fn vcs_info_build(dir: &Path) -> Option<String> {
    let p = dir.join(".cargo_vcs_info.json");
    println!("cargo:rerun-if-changed={}", p.display());
    let s = std::fs::read_to_string(p).ok()?;
    let rest = &s[s.find("\"sha1\"")? + 6..];
    let rest = &rest[rest.find('"')? + 1..];
    let sha: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
    if sha.len() < 7 {
        return None;
    }
    let dirty = s.contains("\"dirty\": true") || s.contains("\"dirty\":true");
    let hash = &sha[..7];
    Some(if dirty {
        format!("{hash}-dirty")
    } else {
        hash.to_string()
    })
}
