//! `--out`: result files a job sends back.
//!
//! After the command, the worker tars the files that match the job's globs
//! and prints the archive as base64 marker lines; the daemon keeps it as
//! `state_dir/out/<id>.tar` until the CLI fetches it. This module unpacks
//! such an archive on the submitter's side, strictly: only regular files and
//! directories, only paths that stay inside the destination.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Most bytes of `--out` files one job sends back.
pub const MAX_OUT: u64 = 256 * 1024 * 1024;

/// What `extract` did.
#[derive(Debug, Default)]
pub struct Extracted {
    /// Files written, relative to the destination, with `/` separators.
    pub files: Vec<String>,
    pub bytes: u64,
    /// Entries left out, with the reason.
    pub skipped: Vec<String>,
}

fn field(b: &[u8]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn octal(b: &[u8]) -> Result<u64, String> {
    if b.first().is_some_and(|c| c & 0x80 != 0) {
        return Err("archive entry too large".into());
    }
    let s = field(b);
    let s = s.trim_matches(|c: char| c == ' ' || c == '\0');
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| format!("bad number {s:?} in archive"))
}

/// `name` split into safe components, or None if it would leave the
/// destination (absolute, `..`, drive letters, backslashes).
pub fn safe_parts(name: &str) -> Option<Vec<&str>> {
    if name.starts_with('/') || name.contains(['\\', ':', '\0']) {
        return None;
    }
    let parts: Vec<&str> = name
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return None;
    }
    Some(parts)
}

/// Parse pax extended header records (`<len> key=value\n`).
fn pax(data: &[u8]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp) = rest.iter().position(|c| *c == b' ') else {
            break;
        };
        let Some(len) = std::str::from_utf8(&rest[..sp])
            .ok()
            .and_then(|l| l.parse::<usize>().ok())
        else {
            break;
        };
        if len <= sp || len > rest.len() {
            break;
        }
        let rec = String::from_utf8_lossy(&rest[sp + 1..len]);
        if let Some((k, v)) = rec.trim_end_matches('\n').split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
        rest = &rest[len..];
    }
    out
}

/// Unpack a tar archive (as made by GNU tar) into `dest`.
pub fn extract(tar: &[u8], dest: &Path) -> Result<Extracted, String> {
    let mut x = Extracted::default();
    let mut pos = 0;
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut written: HashMap<String, PathBuf> = HashMap::new();
    while pos + 512 <= tar.len() {
        let h = &tar[pos..pos + 512];
        if h.iter().all(|c| *c == 0) {
            break;
        }
        let size = octal(&h[124..136])?;
        let kind = h[156];
        let data_start = pos + 512;
        let data_end = data_start
            .checked_add(size as usize)
            .filter(|e| *e <= tar.len())
            .ok_or("the archive is cut short")?;
        let data = &tar[data_start..data_end];
        pos = data_start + (size as usize).div_ceil(512) * 512;

        let mut name = field(&h[0..100]);
        // POSIX ustar has a name prefix here; GNU's "ustar  " format doesn't.
        if &h[257..263] == b"ustar\0" {
            let prefix = field(&h[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        let mut link = field(&h[157..257]);
        match kind {
            b'L' => {
                long_name = Some(field(data));
                continue;
            }
            b'K' => {
                long_link = Some(field(data));
                continue;
            }
            b'x' => {
                let p = pax(data);
                if let Some(n) = p.get("path") {
                    long_name = Some(n.clone());
                }
                if let Some(l) = p.get("linkpath") {
                    long_link = Some(l.clone());
                }
                continue;
            }
            b'g' => continue,
            _ => {}
        }
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(l) = long_link.take() {
            link = l;
        }
        let Some(parts) = safe_parts(&name) else {
            x.skipped
                .push(format!("{name} (path leaves the output dir)"));
            continue;
        };
        let rel = parts.join("/");
        let path = parts.iter().fold(dest.to_path_buf(), |p, c| p.join(c));
        let write = |bytes: &[u8]| -> Result<(), String> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
            std::fs::write(&path, bytes)
                .map_err(|e| format!("cannot write {}: {e}", path.display()))
        };
        match kind {
            b'0' | 0 | b'7' => {
                write(data)?;
                #[cfg(unix)]
                if octal(&h[100..108])? & 0o111 != 0 {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                }
                x.bytes += size;
                written.insert(rel.clone(), path.clone());
                x.files.push(rel);
            }
            b'5' => {
                std::fs::create_dir_all(&path)
                    .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
            }
            // A hard link to a file earlier in this archive.
            b'1' => {
                let from = safe_parts(&link).and_then(|p| written.get(&p.join("/")).cloned());
                match from.map(|f| std::fs::read(&f)) {
                    Some(Ok(bytes)) => {
                        write(&bytes)?;
                        x.bytes += bytes.len() as u64;
                        written.insert(rel.clone(), path.clone());
                        x.files.push(rel);
                    }
                    _ => x.skipped.push(format!("{name} (link to {link})")),
                }
            }
            _ => x.skipped.push(format!("{name} (not a regular file)")),
        }
    }
    Ok(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn tar_of(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("tar")
            .args(["-chf", "-", "--"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    }

    #[test]
    fn unpacks_gnu_tar_with_long_names_dirs_and_links() {
        let src = tempfile::tempdir().unwrap();
        let s = src.path();
        let long = format!("{}/{}.txt", "d".repeat(80), "n".repeat(120));
        std::fs::create_dir_all(s.join(&long).parent().unwrap()).unwrap();
        std::fs::write(s.join(&long), "long").unwrap();
        std::fs::create_dir_all(s.join("out/sub")).unwrap();
        std::fs::write(s.join("out/a.bin"), [0u8, 1, 2, 255]).unwrap();
        std::fs::write(s.join("out/sub/b.txt"), "b\r\n").unwrap();
        std::fs::hard_link(s.join("out/a.bin"), s.join("out/hard.bin")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.bin", s.join("out/sym")).unwrap();
        std::fs::write(s.join("caf\u{e9} \u{2713}.txt"), "u").unwrap();
        let tar = tar_of(s, &["out", &long, "caf\u{e9} \u{2713}.txt"]);
        let dst = tempfile::tempdir().unwrap();
        let x = extract(&tar, dst.path()).unwrap();
        let d = dst.path();
        assert_eq!(std::fs::read(d.join("out/a.bin")).unwrap(), [0, 1, 2, 255]);
        assert_eq!(
            std::fs::read(d.join("out/hard.bin")).unwrap(),
            [0, 1, 2, 255]
        );
        assert_eq!(
            std::fs::read_to_string(d.join("out/sub/b.txt")).unwrap(),
            "b\r\n"
        );
        assert_eq!(std::fs::read_to_string(d.join(&long)).unwrap(), "long");
        assert_eq!(
            std::fs::read_to_string(d.join("caf\u{e9} \u{2713}.txt")).unwrap(),
            "u"
        );
        #[cfg(unix)]
        assert_eq!(std::fs::read(d.join("out/sym")).unwrap(), [0, 1, 2, 255]);
        assert!(x.files.contains(&long), "{x:?}");
        assert!(x.skipped.is_empty(), "{x:?}");
    }

    #[test]
    fn refuses_paths_that_leave_the_destination() {
        for bad in ["/etc/passwd", "../x", "a/../../x", "C:/x", "a\\b", "", "./"] {
            assert!(safe_parts(bad).is_none(), "{bad}");
        }
        assert_eq!(safe_parts("./a//b/").unwrap(), ["a", "b"]);
        // A hand-made archive with an entry that climbs out.
        let mut h = vec![0u8; 512];
        h[..9].copy_from_slice(b"../evil.t");
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(b"00000000003");
        h[156] = b'0';
        let mut tar = h;
        tar.extend_from_slice(&[b'x'; 3]);
        tar.resize(1024 + 1024, 0);
        let parent = tempfile::tempdir().unwrap();
        let dst = parent.path().join("d");
        let x = extract(&tar, &dst).unwrap();
        assert!(x.files.is_empty());
        assert_eq!(x.skipped.len(), 1);
        assert!(!parent.path().join("evil.t").exists());
        // Cut short.
        assert!(extract(&tar[..514], &dst).is_err());
    }
}
