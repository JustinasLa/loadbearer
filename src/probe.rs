//! Host probing: the script we pipe to each host and the parser for its output.
//!
//! The probe is plain `key value` lines so CRLF output from PowerShell on
//! Windows only needs trimming.

use crate::config::Os;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// Logical cores.
    pub cores: u32,
    /// Cores in use right now (all processes, ours included).
    pub busy: f64,
    pub mem_free_mb: u64,
    /// 1-minute load average (Linux only).
    pub load1: Option<f64>,
    pub uname: String,
}

const LINUX_PROBE: &str = r#"main() {
echo "cores $(nproc)"
echo "uname $(uname -sr)"
read -r l1 _ < /proc/loadavg && echo "load1 $l1"
while read -r k v _; do [ "$k" = "MemAvailable:" ] && echo "memfree_kb $v"; done < /proc/meminfo
read -r _ a b c d e f g h _ < /proc/stat
t1=$((a+b+c+d+e+f+g+h)); i1=$((d+e))
sleep 1
read -r _ a b c d e f g h _ < /proc/stat
t2=$((a+b+c+d+e+f+g+h)); i2=$((d+e))
echo "cpustat $((t2-t1)) $((i2-i1))"
echo "lbprobe end"
}
main </dev/null 2>&1
"#;

const WINDOWS_PROBE: &str = r#"main() {
echo "cores $(nproc)"
echo "uname $(uname -s)"
powershell.exe -NoProfile -NonInteractive -Command '$p = (Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average; "loadpct $p"; "memfree_kb " + (Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory'
echo "lbprobe end"
}
main </dev/null 2>&1
"#;

pub fn probe_script(os: Os) -> &'static str {
    match os {
        Os::Linux => LINUX_PROBE,
        Os::Windows => WINDOWS_PROBE,
    }
}

pub fn parse_probe(output: &str) -> Result<ProbeResult> {
    let mut cores = None;
    let mut load1 = None;
    let mut loadpct = None;
    let mut cpustat = None;
    let mut mem_kb = 0u64;
    let mut uname = String::new();
    let mut complete = false;
    for line in output.lines() {
        let line = line.trim();
        let (key, val) = match line.split_once(char::is_whitespace) {
            Some((k, v)) => (k, v.trim()),
            None => (line, ""),
        };
        match key {
            "cores" => cores = val.parse::<u32>().ok().filter(|c| *c > 0),
            "load1" => load1 = val.parse::<f64>().ok(),
            "loadpct" => loadpct = val.parse::<f64>().ok(),
            "memfree_kb" => mem_kb = val.parse().unwrap_or(0),
            "uname" => uname = val.to_string(),
            "cpustat" => {
                let mut it = val.split_whitespace().map(|x| x.parse::<f64>());
                if let (Some(Ok(total)), Some(Ok(idle))) = (it.next(), it.next())
                    && total > 0.0
                {
                    cpustat = Some((total, idle));
                }
            }
            "lbprobe" if val == "end" => complete = true,
            _ => {}
        }
    }
    let Some(cores) = cores else {
        bail!(
            "probe output has no core count: {:?}",
            truncate(output, 300)
        );
    };
    if !complete {
        bail!("probe output incomplete: {:?}", truncate(output, 300));
    }
    let c = cores as f64;
    let busy = if let Some((total, idle)) = cpustat {
        c * (1.0 - idle / total)
    } else if let Some(pct) = loadpct {
        c * pct / 100.0
    } else {
        load1.unwrap_or(0.0)
    };
    Ok(ProbeResult {
        cores,
        busy: busy.clamp(0.0, c),
        mem_free_mb: mem_kb / 1024,
        load1,
        uname,
    })
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux() {
        let out = "cores 8\nuname Linux 6.8.0\nload1 2.50\nmemfree_kb 17825792\ncpustat 800 600\nlbprobe end\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.cores, 8);
        assert!((p.busy - 2.0).abs() < 1e-9, "busy from /proc/stat delta");
        assert_eq!(p.mem_free_mb, 17408);
        assert_eq!(p.load1, Some(2.5));
        assert_eq!(p.uname, "Linux 6.8.0");
    }

    #[test]
    fn parses_windows_crlf() {
        let out = "cores 16\nuname MINGW64_NT-10.0-26320\r\nloadpct 25\r\nmemfree_kb 7361584\r\nlbprobe end\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.cores, 16);
        assert!((p.busy - 4.0).abs() < 1e-9);
        assert_eq!(p.mem_free_mb, 7189);
        assert_eq!(p.load1, None);
    }

    #[test]
    fn falls_back_to_loadavg_and_clamps() {
        let p = parse_probe("cores 4\nload1 9.0\nlbprobe end\n").unwrap();
        assert_eq!(p.busy, 4.0);
        let p = parse_probe("cores 4\nloadpct \r\nlbprobe end\n").unwrap();
        assert_eq!(p.busy, 0.0, "empty LoadPercentage means idle");
    }

    #[test]
    fn rejects_garbage_and_truncated() {
        assert!(parse_probe("").is_err());
        assert!(parse_probe("bash: nproc: command not found\nlbprobe end").is_err());
        assert!(parse_probe("cores 4\n").is_err(), "no end marker");
    }

    #[test]
    fn scripts_are_wrapped() {
        for os in [Os::Linux, Os::Windows] {
            let s = probe_script(os);
            assert!(s.starts_with("main() {"));
            assert!(s.trim_end().ends_with("main </dev/null 2>&1"));
        }
    }
}
