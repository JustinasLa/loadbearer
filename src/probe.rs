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
    /// NVIDIA GPUs from nvidia-smi; empty when there is none or no driver.
    #[serde(default)]
    pub gpus: Vec<Gpu>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    /// The index CUDA_VISIBLE_DEVICES uses.
    pub index: u32,
    pub name: String,
    pub mem_mb: u64,
    pub mem_used_mb: u64,
    /// Utilization in percent at probe time.
    pub util: u32,
}

/// Prints one `gpu <index>, <name>, <MiB>, <MiB used>, <util%>` line per GPU.
const GPU_PROBE: &str = "command -v nvidia-smi >/dev/null 2>&1 && timeout 5 nvidia-smi --query-gpu=index,name,memory.total,memory.used,utilization.gpu --format=csv,noheader,nounits 2>/dev/null | while IFS= read -r l; do echo \"gpu $l\"; done
";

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
@GPU@echo "lbprobe end"
}
main </dev/null 2>&1
"#;

const WINDOWS_PROBE: &str = r#"main() {
echo "cores $(nproc)"
echo "uname $(uname -s)"
powershell.exe -NoProfile -NonInteractive -Command '$p = (Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average; "loadpct $p"; "memfree_kb " + (Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory'
@GPU@echo "lbprobe end"
}
main </dev/null 2>&1
"#;

pub fn probe_script(os: Os) -> String {
    let s = match os {
        Os::Linux => LINUX_PROBE,
        Os::Windows => WINDOWS_PROBE,
    };
    s.replace("@GPU@", GPU_PROBE)
}

/// `0, NVIDIA GeForce RTX 2070 SUPER, 8192, 1234, 5` (util may be `[N/A]`).
fn parse_gpu(val: &str) -> Option<Gpu> {
    let parts: Vec<&str> = val.split(',').map(str::trim).collect();
    if parts.len() < 5 {
        return None;
    }
    let n = parts.len();
    Some(Gpu {
        index: parts[0].parse().ok()?,
        name: parts[1..n - 3].join(","),
        mem_mb: parts[n - 3].parse().unwrap_or(0),
        mem_used_mb: parts[n - 2].parse().unwrap_or(0),
        util: parts[n - 1].parse().unwrap_or(0),
    })
}

pub fn parse_probe(output: &str) -> Result<ProbeResult> {
    let mut cores = None;
    let mut load1 = None;
    let mut loadpct = None;
    let mut cpustat = None;
    let mut mem_kb = 0u64;
    let mut uname = String::new();
    let mut gpus = Vec::new();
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
            "gpu" => gpus.extend(parse_gpu(val)),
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
        gpus,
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
    fn parses_gpus() {
        let out = "cores 16\ngpu 0, NVIDIA GeForce RTX 2070 SUPER, 8192, 1234, 5\r\ngpu 1, A100, 40960, 0, [N/A]\ngpu junk\nlbprobe end\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.gpus.len(), 2);
        assert_eq!(
            p.gpus[0],
            Gpu {
                index: 0,
                name: "NVIDIA GeForce RTX 2070 SUPER".into(),
                mem_mb: 8192,
                mem_used_mb: 1234,
                util: 5,
            }
        );
        assert_eq!((p.gpus[1].index, p.gpus[1].util), (1, 0));
        assert!(
            parse_probe("cores 2\nlbprobe end\n")
                .unwrap()
                .gpus
                .is_empty()
        );
    }

    #[test]
    fn gpu_probe_runs_without_nvidia_smi() {
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "PATH=/nonexistent:/usr/bin:/bin; {}",
                probe_script(Os::Linux)
            ))
            .output()
            .unwrap();
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert!(p.gpus.is_empty());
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
            assert!(s.contains("nvidia-smi") && !s.contains("@GPU@"));
            assert!(s.starts_with("main() {"));
            assert!(s.trim_end().ends_with("main </dev/null 2>&1"));
        }
    }
}
