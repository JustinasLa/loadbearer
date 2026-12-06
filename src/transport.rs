//! Runs a bash script on a host: `sh -c <shell>` locally, or the system `ssh`
//! binary for remote hosts so ~/.ssh/config, keys and known_hosts apply.

use crate::config::{HostConfig, SshDest};
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Jobs per multiplexed ssh connection. sshd's MaxSessions defaults to 10;
/// stay under it and leave room.
pub const JOBS_PER_MUX: u32 = 8;

/// Which ssh control socket a command uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mux {
    /// Probes and cancels.
    Control,
    /// The Nth job connection pool.
    Job(usize),
}

fn control_path(mux_dir: &Path, mux: Mux) -> String {
    let tag = match mux {
        Mux::Control => "ctl".to_string(),
        Mux::Job(n) => format!("j{n}"),
    };
    format!("ControlPath={}/%C-{tag}", mux_dir.display())
}

fn common_opts(mux_dir: &Path, mux: Mux, master: &str) -> Vec<String> {
    let mut args = Vec::new();
    for o in [
        "BatchMode=yes".to_string(),
        "ConnectTimeout=10".to_string(),
        "ServerAliveInterval=15".to_string(),
        "ServerAliveCountMax=4".to_string(),
        format!("ControlMaster={master}"),
        control_path(mux_dir, mux),
        "ControlPersist=120".to_string(),
    ] {
        args.push("-o".into());
        args.push(o);
    }
    args
}

/// How a host's shell is started so it can read lines from a stdin that
/// stays open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// Run the shell command as it is.
    Plain,
    /// Windows hosts whose ssh default shell is PowerShell: bash started
    /// there sees garbage whenever its stdin is empty, so PowerShell starts
    /// bash itself and forwards stdin to it line by line.
    Pump,
}

/// PowerShell that starts `shell` and forwards its own stdin to it, or None
/// if `shell` can't be split into a program and arguments safely.
pub fn pump_command(shell: &str) -> Option<String> {
    pump_command_prio(shell, false)
}

/// Like [`pump_command`], optionally lowering the worker shell's Windows
/// priority class once at startup so individual jobs inherit it without
/// spawning `nice` + `bash` per job.
pub fn pump_command_prio(shell: &str, low_cpu_priority: bool) -> Option<String> {
    let (exe, args) = shell.trim().split_once(' ').unwrap_or((shell.trim(), ""));
    if exe.is_empty() || shell.contains(['"', '\'', '`', '$']) {
        return None;
    }
    let prio = if low_cpu_priority {
        "try{$p.PriorityClass='BelowNormal'}catch{};"
    } else {
        ""
    };
    Some(format!(
        "$s=New-Object Diagnostics.ProcessStartInfo '{exe}','{args}';\
         $s.UseShellExecute=$false;$s.RedirectStandardInput=$true;\
         $p=[Diagnostics.Process]::Start($s);{prio}$w=$p.StandardInput;\
         foreach($l in $input){{$w.Write($l+[char]10);$w.Flush()}};\
         $w.Close();$p.WaitForExit();exit $p.ExitCode",
        args = args.trim()
    ))
}

pub fn ssh_args(to: &SshDest, shell: &str, mux_dir: &Path, mux: Mux) -> Vec<String> {
    let mut args: Vec<String> = vec!["-T".into()];
    args.extend(common_opts(mux_dir, mux, "auto"));
    args.extend(to.opts.iter().cloned());
    args.push(to.dest.clone());
    args.push(shell.to_string());
    args
}

/// Make sure the control master for `mux` is up, so the jobs that follow only
/// open channels on it. Without this, many jobs starting at once each open
/// their own connection and trip sshd's MaxStartups (connection resets).
/// Call it with a per-pool lock held. A no-op for local hosts.
pub async fn ensure_master(host: &HostConfig, mux_dir: &Path, mux: Mux) -> Result<()> {
    let Some(to) = host.ssh_dest() else {
        return Ok(());
    };
    let alias = &to.dest;
    let check = Command::new("ssh")
        .args(["-o", &control_path(mux_dir, mux)])
        .args(&to.opts)
        .args(["-O", "check", alias])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if check.map(|s| s.success()).unwrap_or(false) {
        return Ok(());
    }
    // -f: background once authenticated; -N: no remote command.
    let err_file = mux_dir.join(format!("master-{}.err", host.name));
    let err = std::fs::File::create(&err_file)?;
    let mut cmd = Command::new("ssh");
    cmd.args(["-f", "-N"])
        .args(common_opts(mux_dir, mux, "yes"))
        .args(&to.opts)
        .arg(alias)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(err)
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(25), cmd.status()).await;
    let detail = std::fs::read_to_string(&err_file).unwrap_or_default();
    let _ = std::fs::remove_file(&err_file);
    match status {
        Ok(Ok(s)) if s.success() => Ok(()),
        Ok(Ok(s)) => Err(anyhow!(
            "ssh {alias} failed (exit {}): {}",
            s.code().unwrap_or(-1),
            last_line(&detail)
        )),
        Ok(Err(e)) => Err(anyhow!("cannot run ssh: {e}")),
        Err(_) => Err(anyhow!("ssh {alias} timed out")),
    }
}

/// The last line of `s` that isn't blank (ssh puts the reason there).
pub fn last_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
}

/// A command that reads a bash script on stdin and runs it on `host`.
pub fn command(host: &HostConfig, mux_dir: &Path, mux: Mux, launch: Launch) -> Command {
    let mut cmd = match host.ssh_dest() {
        Some(to) => {
            let shell = match launch {
                Launch::Plain => host.shell(),
                Launch::Pump => pump_command_prio(&host.shell(), host.low_cpu_priority)
                    .unwrap_or_else(|| host.shell()),
            };
            let mut c = Command::new("ssh");
            c.args(ssh_args(&to, &shell, mux_dir, mux));
            c
        }
        None => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(host.shell());
            // The daemon's own systemd hand-off isn't for its jobs.
            for k in crate::secretstore::SYSTEMD_ENV {
                c.env_remove(k);
            }
            c
        }
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

#[derive(Debug)]
pub struct ScriptOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Run a short script (probe, cancel) to completion with a timeout.
pub async fn run_script(
    host: &HostConfig,
    mux_dir: &Path,
    script: &str,
    timeout: Duration,
) -> Result<ScriptOutput> {
    let mut child = command(host, mux_dir, Mux::Control, Launch::Plain)
        .spawn()
        .with_context(|| format!("cannot start transport for {}", host.name))?;
    let mut stdin = child.stdin.take().expect("piped");
    let script = script.to_string();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(script.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let work = async {
        let mut o = Vec::new();
        let mut e = Vec::new();
        let (r1, r2, status) = tokio::join!(
            out.read_to_end(&mut o),
            err.read_to_end(&mut e),
            child.wait()
        );
        r1?;
        r2?;
        let status = status?;
        anyhow::Ok(ScriptOutput {
            code: status.code(),
            stdout: String::from_utf8_lossy(&o).into_owned(),
            stderr: String::from_utf8_lossy(&e).into_owned(),
        })
    };
    let res = tokio::time::timeout(timeout, work).await;
    writer.abort();
    match res {
        Ok(r) => r,
        Err(_) => Err(anyhow!("timed out after {}s", timeout.as_secs())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_args_keep_batchmode_and_mux() {
        let to = SshDest {
            opts: vec!["-o".into(), "Port=22001".into()],
            dest: "my-desktop".into(),
        };
        let a = ssh_args(
            &to,
            r"C:\PROGRA~1\Git\bin\bash.exe -s",
            Path::new("/s/mux"),
            Mux::Job(1),
        );
        assert!(a.contains(&"BatchMode=yes".to_string()));
        assert!(a.contains(&"ControlPath=/s/mux/%C-j1".to_string()));
        assert!(!a.iter().any(|x| x.contains("StrictHostKeyChecking")));
        assert_eq!(a[a.len() - 3], "Port=22001");
        assert_eq!(a[a.len() - 2], "my-desktop");
        assert_eq!(a[a.len() - 1], r"C:\PROGRA~1\Git\bin\bash.exe -s");
    }

    #[test]
    fn pump_wraps_the_shell_for_powershell() {
        let p = pump_command(r"C:\PROGRA~1\Git\bin\bash.exe -s").unwrap();
        assert!(p.contains(r"ProcessStartInfo 'C:\PROGRA~1\Git\bin\bash.exe','-s';"));
        assert!(p.contains("foreach($l in $input){$w.Write($l+[char]10);$w.Flush()};"));
        assert!(!p.contains('"') && !p.contains('\n') && p.is_ascii());
        assert!(pump_command("bash -c 'x'").is_none());
        assert!(pump_command("").is_none());
    }

    #[tokio::test]
    async fn local_script_runs() {
        let host: HostConfig = toml::from_str("name='l'").unwrap();
        let out = run_script(
            &host,
            Path::new("/tmp"),
            "echo hi; echo err >&2; exit 3",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout, "hi\n");
        assert_eq!(out.stderr, "err\n");
    }

    #[tokio::test]
    async fn local_script_times_out() {
        let host: HostConfig = toml::from_str("name='l'").unwrap();
        let r = run_script(
            &host,
            Path::new("/tmp"),
            "sleep 5",
            Duration::from_millis(200),
        )
        .await;
        assert!(r.is_err());
    }
}
