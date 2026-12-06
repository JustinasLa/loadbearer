//! Host probing: the script we pipe to each host and the parser for its output.
//!
//! The probe is plain `key value` lines so CRLF output from PowerShell on
//! Windows only needs trimming.

use crate::api::GpuVendor;
use crate::config::{Os, is_safe_name};
use crate::script::sh_path;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// Logical cores.
    pub cores: u32,
    /// Cores in use right now (all processes, ours included).
    pub busy: f64,
    pub mem_free_mb: u64,
    /// Physical RAM; 0 if the probe couldn't tell.
    #[serde(default)]
    pub mem_total_mb: u64,
    /// 1-minute load average (Linux only).
    pub load1: Option<f64>,
    /// CPU pressure: the share of the last 10 seconds, in percent, in which
    /// some task was waiting for a CPU (`/proc/pressure/cpu` `some avg10`).
    /// Linux 4.20+ with PSI enabled; None elsewhere (WSL1, Windows).
    #[serde(default)]
    pub cpu_pressure: Option<f64>,
    pub uname: String,
    /// GPUs from nvidia-smi, then rocm-smi (or amd-smi); empty when there
    /// is none or no driver.
    #[serde(default)]
    pub gpus: Vec<Gpu>,
    /// Free and total space on the filesystem that holds `base_dir`.
    #[serde(default)]
    pub disk_free_mb: Option<u64>,
    #[serde(default)]
    pub disk_total_mb: Option<u64>,
    /// The configured tools found on the job shell's PATH.
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    /// The vendor tool's index: what CUDA_VISIBLE_DEVICES (NVIDIA) or
    /// ROCR_VISIBLE_DEVICES (AMD) takes.
    pub index: u32,
    #[serde(default)]
    pub vendor: GpuVendor,
    pub name: String,
    pub mem_mb: u64,
    pub mem_used_mb: u64,
    /// Utilization in percent at probe time.
    pub util: u32,
}

/// NVIDIA: one `gpu <index>, <name>, <MiB>, <MiB used>, <util%>` line per
/// GPU. AMD: rocm-smi's JSON on one `rocm_smi` line or, where only the newer
/// amd-smi is installed, its `amd_smi_static` and `amd_smi_metric` JSON
/// (both are Linux-only; Windows has neither). `command -v` is a builtin,
/// so a host without them pays no fork.
const GPU_PROBE: &str = r#"command -v nvidia-smi >/dev/null 2>&1 && timeout 5 nvidia-smi --query-gpu=index,name,memory.total,memory.used,utilization.gpu --format=csv,noheader,nounits 2>/dev/null | while IFS= read -r l; do echo "gpu $l"; done
if command -v rocm-smi >/dev/null 2>&1; then
lb_j=$(timeout 5 rocm-smi --showproductname --showmeminfo vram --showuse --json 2>/dev/null | tr -d '\r\n'); [ -n "$lb_j" ] && echo "rocm_smi $lb_j"
elif command -v amd-smi >/dev/null 2>&1; then
lb_j=$(timeout 5 amd-smi static --asic --json 2>/dev/null | tr -d '\r\n'); [ -n "$lb_j" ] && echo "amd_smi_static $lb_j"
lb_j=$(timeout 5 amd-smi metric --usage --mem-usage --json 2>/dev/null | tr -d '\r\n'); [ -n "$lb_j" ] && echo "amd_smi_metric $lb_j"
fi
"#;

/// Prints `disk_kb <free> <total>` for the filesystem that holds the base
/// dir (or its nearest existing parent). GNU df on Linux and in Git Bash.
const DISK_PROBE: &str = r#"lb_d=@BASE@
while [ ! -d "$lb_d" ] && [ "$lb_d" != / ] && [ "$lb_d" != . ]; do lb_d=$(dirname "$lb_d"); done
df -k --output=avail,size "$lb_d" 2>/dev/null | { read -r _; read -r a t && echo "disk_kb $a $t"; }
"#;

/// Prints `tool <name>` for each tool on PATH. `hash` looks it up without a
/// fork (forks are slow in Git Bash). On Windows, `python3` can be the
/// Microsoft Store's stand-in that only says "Python was not found": skip it.
const TOOL_PROBE: &str = r#"for t in @TOOLS@; do hash "$t" 2>/dev/null || continue
case "${BASH_CMDS[$t]}" in */WindowsApps/*) case "$(readlink "${BASH_CMDS[$t]}" 2>/dev/null)" in *AppInstallerPythonRedirector*) continue;; esac;; esac
echo "tool $t"; done
"#;

const LINUX_PROBE: &str = r#"main() {
echo "cores $(nproc)"
echo "uname $(uname -sr)"
read -r l1 _ < /proc/loadavg && echo "load1 $l1"
{ while read -r k a _; do [ "$k" = some ] && echo "cpu_some10 ${a#avg10=}"; done < /proc/pressure/cpu; } 2>/dev/null
ma=; mf=0
while read -r k v _; do case $k in MemAvailable:) ma=$v;; MemFree:|Buffers:|Cached:) mf=$((mf+v));; MemTotal:) echo "memtotal_kb $v";; esac; done < /proc/meminfo
echo "memfree_kb ${ma:-$mf}"
read -r _ a b c d e f g h _ < /proc/stat
t1=$((a+b+c+d+e+f+g+h)); i1=$((d+e))
sleep 0.2
read -r _ a b c d e f g h _ < /proc/stat
t2=$((a+b+c+d+e+f+g+h)); i2=$((d+e))
echo "cpustat $((t2-t1)) $((i2-i1))"
@GPU@@DISK@@TOOLPROBE@echo "lbprobe end"
}
main </dev/null 2>&1
"#;

const WINDOWS_PROBE: &str = r#"main() {
echo "cores $(nproc)"
echo "uname $(uname -s)"
powershell.exe -NoProfile -NonInteractive -Command '$p = (Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average; "loadpct $p"; $os = Get-CimInstance Win32_OperatingSystem; "memfree_kb " + $os.FreePhysicalMemory; "memtotal_kb " + $os.TotalVisibleMemorySize'
@GPU@@DISK@@TOOLPROBE@echo "lbprobe end"
}
main </dev/null 2>&1
"#;

/// The probe for a host whose working root is `base_dir`, looking for
/// `tools` on PATH. Tools are safe names (the config checks), so they go
/// into the script as they are.
pub fn probe_script(os: Os, base_dir: &str, tools: &[String]) -> String {
    let s = match os {
        Os::Linux => LINUX_PROBE,
        Os::Windows => WINDOWS_PROBE,
    };
    let names: Vec<&str> = tools
        .iter()
        .map(String::as_str)
        .filter(|t| is_safe_name(t))
        .collect();
    let tool_probe = if names.is_empty() {
        String::new()
    } else {
        TOOL_PROBE.replace("@TOOLS@", &names.join(" "))
    };
    s.replace("@GPU@", GPU_PROBE)
        .replace("@DISK@", &DISK_PROBE.replace("@BASE@", &sh_path(base_dir)))
        .replace("@TOOLPROBE@", &tool_probe)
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
        vendor: GpuVendor::Nvidia,
        name: parts[1..n - 3].join(","),
        mem_mb: parts[n - 3].parse().unwrap_or(0),
        mem_used_mb: parts[n - 2].parse().unwrap_or(0),
        util: parts[n - 1].parse().unwrap_or(0),
    })
}

/// The first JSON value in `s`, skipping any text before it (some versions
/// print a warning first).
fn first_json(s: &str) -> Option<serde_json::Value> {
    let start = s.find(['{', '['])?;
    let mut de = serde_json::Deserializer::from_str(&s[start..]).into_iter();
    de.next()?.ok()
}

/// A field of a JSON object, matching the name in any case (rocm-smi
/// spells `Card series` and `Card Series` in different versions).
fn field<'a>(v: &'a serde_json::Value, names: &[&str]) -> Option<&'a serde_json::Value> {
    let obj = v.as_object()?;
    names
        .iter()
        .find_map(|n| obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)))
        .map(|(_, v)| v)
}

/// A number given as a JSON number, a string (`"17163091968"`, `"65520 MB"`,
/// `"12 %"`) or amd-smi's `{"value": 65520, "unit": "MB"}`, with its unit
/// (empty if none). `N/A` and the like are None.
fn amount(v: &serde_json::Value) -> Option<(f64, String)> {
    use serde_json::Value;
    match v {
        Value::Number(n) => Some((n.as_f64()?, String::new())),
        Value::String(s) => {
            let s = s.trim();
            let end = s
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(s.len());
            let n: f64 = s[..end].parse().ok()?;
            Some((n, s[end..].trim().to_string()))
        }
        Value::Object(_) => {
            let (n, _) = amount(field(v, &["value"])?)?;
            let unit = field(v, &["unit"]).and_then(Value::as_str).unwrap_or("");
            Some((n, unit.to_string()))
        }
        _ => None,
    }
}

/// An amount of memory in MiB; a number without a unit is `default_unit`.
fn mib(v: &serde_json::Value, default_unit: &str) -> Option<u64> {
    let (n, unit) = amount(v)?;
    let unit = if unit.is_empty() { default_unit } else { &unit };
    let mul = match unit.to_ascii_uppercase().as_str() {
        "B" => 1.0 / (1024.0 * 1024.0),
        "KB" | "KIB" => 1.0 / 1024.0,
        "MB" | "MIB" => 1.0,
        "GB" | "GIB" => 1024.0,
        _ => return None,
    };
    Some((n * mul) as u64)
}

fn percent(v: Option<&serde_json::Value>) -> u32 {
    v.and_then(amount)
        .map_or(0, |(n, _)| n.clamp(0.0, 100.0) as u32)
}

/// `rocm-smi --showproductname --showmeminfo vram --showuse --json`:
/// `{"card0": {"GPU use (%)": "0", "VRAM Total Memory (B)": "17163091968",
/// "VRAM Total Used Memory (B)": "15024128", "Card series": "Navi 21 ...",
/// ...}}`. `cardN` is rocm-smi's GPU index, as `GPU[N]` in its table.
fn parse_rocm_smi(val: &str) -> Vec<Gpu> {
    let Some(serde_json::Value::Object(cards)) = first_json(val) else {
        return Vec::new();
    };
    let mut gpus: Vec<Gpu> = cards
        .iter()
        .filter_map(|(k, card)| {
            let index = k.strip_prefix("card")?.parse().ok()?;
            let name = field(card, &["Card Series", "Device Name", "Card Model"])
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("N/A"))
                .unwrap_or("AMD GPU");
            Some(Gpu {
                index,
                vendor: GpuVendor::Amd,
                name: name.to_string(),
                mem_mb: field(card, &["VRAM Total Memory (B)"])
                    .and_then(|v| mib(v, "B"))
                    .unwrap_or(0),
                mem_used_mb: field(card, &["VRAM Total Used Memory (B)"])
                    .and_then(|v| mib(v, "B"))
                    .unwrap_or(0),
                util: percent(field(card, &["GPU use (%)"])),
            })
        })
        .collect();
    gpus.sort_by_key(|g| g.index);
    gpus
}

/// amd-smi prints a list of `{"gpu": N, ...}`, a single such object, or
/// (newer versions) `{"gpu_data": [...]}`.
fn amd_smi_items(val: &str) -> Vec<(u32, serde_json::Value)> {
    use serde_json::Value;
    let items = match first_json(val) {
        Some(Value::Array(a)) => a,
        Some(v) => match field(&v, &["gpu_data"]) {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![v],
        },
        None => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|it| {
            let (i, _) = amount(field(&it, &["gpu"])?)?;
            Some((i as u32, it))
        })
        .collect()
}

/// `amd-smi static --asic --json` (names) joined with `amd-smi metric
/// --usage --mem-usage --json` (memory and use) on the GPU index.
fn parse_amd_smi(statics: &str, metrics: &str) -> Vec<Gpu> {
    let names: Vec<(u32, String)> = amd_smi_items(statics)
        .into_iter()
        .filter_map(|(i, it)| {
            let n = field(field(&it, &["asic"])?, &["market_name"])?.as_str()?;
            Some((i, n.trim().to_string()))
        })
        .collect();
    let mut gpus: Vec<Gpu> = amd_smi_items(metrics)
        .into_iter()
        .map(|(index, it)| {
            let mem = field(&it, &["mem_usage"]);
            let get = |k: &str| mem.and_then(|m| field(m, &[k])).and_then(|v| mib(v, "MB"));
            let usage = field(&it, &["usage"]);
            Gpu {
                index,
                vendor: GpuVendor::Amd,
                name: String::new(),
                mem_mb: get("total_vram").unwrap_or(0),
                mem_used_mb: get("used_vram").unwrap_or(0),
                util: percent(usage.and_then(|u| field(u, &["gfx_activity"]))),
            }
        })
        .collect();
    // GPUs the metric call missed (it failed or timed out) still count.
    for (i, _) in &names {
        if !gpus.iter().any(|g| g.index == *i) {
            gpus.push(Gpu {
                index: *i,
                vendor: GpuVendor::Amd,
                name: String::new(),
                mem_mb: 0,
                mem_used_mb: 0,
                util: 0,
            });
        }
    }
    for g in &mut gpus {
        g.name = names
            .iter()
            .find(|(i, n)| *i == g.index && !n.is_empty() && !n.eq_ignore_ascii_case("N/A"))
            .map_or_else(|| "AMD GPU".to_string(), |(_, n)| n.clone());
    }
    gpus.sort_by_key(|g| g.index);
    gpus.dedup_by_key(|g| g.index);
    gpus
}

pub fn parse_probe(output: &str) -> Result<ProbeResult> {
    let mut cores = None;
    let mut load1 = None;
    let mut cpu_pressure = None;
    let mut loadpct = None;
    let mut cpustat = None;
    let mut mem_kb = 0u64;
    let mut total_kb = 0u64;
    let mut uname = String::new();
    let mut gpus = Vec::new();
    let mut amd = Vec::new();
    let (mut amd_static, mut amd_metric) = (None, None);
    let mut disk = None;
    let mut tools: Vec<String> = Vec::new();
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
            "cpu_some10" => {
                cpu_pressure = val
                    .parse::<f64>()
                    .ok()
                    .filter(|p| p.is_finite() && *p >= 0.0)
            }
            "loadpct" => loadpct = val.parse::<f64>().ok(),
            "memfree_kb" => mem_kb = val.parse().unwrap_or(0),
            "memtotal_kb" => total_kb = val.parse().unwrap_or(0),
            "uname" => uname = val.to_string(),
            "gpu" => gpus.extend(parse_gpu(val)),
            "rocm_smi" => amd = parse_rocm_smi(val),
            "amd_smi_static" => amd_static = Some(val),
            "amd_smi_metric" => amd_metric = Some(val),
            "tool" if is_safe_name(val) && !tools.iter().any(|t| t == val) => {
                tools.push(val.to_string())
            }
            "disk_kb" => {
                let mut it = val.split_whitespace().map(|x| x.parse::<u64>());
                if let (Some(Ok(free)), Some(Ok(total))) = (it.next(), it.next())
                    && total > 0
                {
                    disk = Some((free / 1024, total / 1024));
                }
            }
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
    if amd.is_empty() && (amd_static.is_some() || amd_metric.is_some()) {
        amd = parse_amd_smi(amd_static.unwrap_or(""), amd_metric.unwrap_or(""));
    }
    gpus.extend(amd);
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
        mem_total_mb: total_kb / 1024,
        load1,
        cpu_pressure,
        uname,
        gpus,
        disk_free_mb: disk.map(|d| d.0),
        disk_total_mb: disk.map(|d| d.1),
        tools,
    })
}

/// Free and total MB on the filesystem that holds `path`, from GNU df.
pub async fn local_disk(path: &std::path::Path) -> Option<(u64, u64)> {
    let out = tokio::process::Command::new("df")
        .args(["-k", "--output=avail,size"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .map(str::parse::<u64>);
    match (it.next(), it.next()) {
        (Some(Ok(free)), Some(Ok(total))) if total > 0 => Some((free / 1024, total / 1024)),
        _ => None,
    }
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
        let out = "cores 8\nuname Linux 6.8.0\nload1 2.50\nmemfree_kb 17825792\nmemtotal_kb 24607600\ncpustat 800 600\nlbprobe end\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.cores, 8);
        assert!((p.busy - 2.0).abs() < 1e-9, "busy from /proc/stat delta");
        assert_eq!(p.mem_free_mb, 17408);
        assert_eq!(p.mem_total_mb, 24030);
        assert_eq!(p.load1, Some(2.5));
        assert_eq!(p.cpu_pressure, None, "no PSI line");
        assert_eq!(p.uname, "Linux 6.8.0");
        let p = parse_probe("cores 8\nload1 17.2\ncpu_some10 93.41\nlbprobe end\n").unwrap();
        assert_eq!((p.load1, p.cpu_pressure), (Some(17.2), Some(93.41)));
        let p = parse_probe("cores 8\ncpu_some10 junk\nlbprobe end\n").unwrap();
        assert_eq!(p.cpu_pressure, None);
    }

    #[test]
    fn parses_windows_crlf() {
        let out = "cores 16\nuname MINGW64_NT-10.0-26320\r\nloadpct 25\r\nmemfree_kb 7361584\r\nmemtotal_kb 16695496\r\nlbprobe end\n";
        let p = parse_probe(out).unwrap();
        assert_eq!(p.cores, 16);
        assert!((p.busy - 4.0).abs() < 1e-9);
        assert_eq!(p.mem_free_mb, 7189);
        assert_eq!(p.mem_total_mb, 16304);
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
                vendor: GpuVendor::Nvidia,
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

    // AMD fixtures: the JSON shapes in AMD's rocm-smi and amd-smi docs and
    // bug reports, in the spellings different ROCm versions use. Not
    // captured from a machine here (none has an AMD GPU).

    /// ROCm 5.x rocm-smi: lower-case keys, values as strings, a warning
    /// printed before the JSON and a `system` entry that isn't a card.
    const ROCM_SMI_5: &str = r#"WARNING: Unlocked monitor_devices lock; it should have been locked{"card0": {"GPU use (%)": "3", "VRAM Total Memory (B)": "17163091968", "VRAM Total Used Memory (B)": "15024128", "Card series": "Navi 21 [Radeon RX 6800/6800 XT / 6900 XT]", "Card model": "0x73bf", "Card vendor": "Advanced Micro Devices, Inc. [AMD/ATI]", "Card SKU": "001"}, "system": {"Driver version": "6.2.4"}}"#;

    /// ROCm 6.x rocm-smi, two cards, Title Case keys and an N/A use.
    const ROCM_SMI_6: &str = r#"{"card1": {"GPU use (%)": "N/A", "VRAM Total Memory (B)": "68702699520", "VRAM Total Used Memory (B)": "11071488", "Card Series": "AMD Instinct MI210", "Card Model": "0x740f", "Card Vendor": "Advanced Micro Devices, Inc. [AMD/ATI]", "Card SKU": "D67301", "GFX Version": "gfx90a"}, "card0": {"GPU use (%)": "100", "VRAM Total Memory (B)": "68702699520", "VRAM Total Used Memory (B)": "34351349760", "Card Series": "AMD Instinct MI210", "Card Model": "0x740f"}}"#;

    #[test]
    fn parses_rocm_smi() {
        let p = parse_probe(&format!("cores 8\nrocm_smi {ROCM_SMI_5}\r\nlbprobe end\n")).unwrap();
        assert_eq!(
            p.gpus,
            [Gpu {
                index: 0,
                vendor: GpuVendor::Amd,
                name: "Navi 21 [Radeon RX 6800/6800 XT / 6900 XT]".into(),
                mem_mb: 16368,
                mem_used_mb: 14,
                util: 3,
            }]
        );
        let p = parse_probe(&format!("cores 8\nrocm_smi {ROCM_SMI_6}\nlbprobe end\n")).unwrap();
        let got: Vec<_> = p
            .gpus
            .iter()
            .map(|g| (g.index, g.name.as_str(), g.mem_mb, g.mem_used_mb, g.util))
            .collect();
        assert_eq!(
            got,
            [
                (0, "AMD Instinct MI210", 65520, 32760, 100),
                (1, "AMD Instinct MI210", 65520, 10, 0)
            ]
        );
        // Not JSON (no driver loaded), or no product name: no GPU, or a generic one.
        let p = parse_probe("cores 2\nrocm_smi ERROR: amdgpu not found in modules\nlbprobe end\n");
        assert!(p.unwrap().gpus.is_empty());
        let p = parse_probe("cores 2\nrocm_smi {\"card3\": {}}\nlbprobe end\n").unwrap();
        assert_eq!((p.gpus[0].index, p.gpus[0].name.as_str()), (3, "AMD GPU"));
    }

    #[test]
    fn parses_amd_smi() {
        // ROCm 6.1: lists, {"value", "unit"} objects.
        let statics = r#"[{"gpu": 0, "asic": {"market_name": "AMD Instinct MI300X", "vendor_id": "0x1002", "device_id": "0x74a1", "target_graphics_version": "gfx942"}}, {"gpu": 1, "asic": {"market_name": "N/A"}}]"#;
        let metrics = r#"[{"gpu": 0, "usage": {"gfx_activity": {"value": 42, "unit": "%"}, "umc_activity": {"value": 0, "unit": "%"}, "mm_activity": "N/A"}, "mem_usage": {"total_vram": {"value": 196592, "unit": "MB"}, "used_vram": {"value": 283, "unit": "MB"}, "free_vram": {"value": 196309, "unit": "MB"}}}, {"gpu": 1, "usage": {"gfx_activity": "N/A"}, "mem_usage": {"total_vram": {"value": 192, "unit": "GB"}, "used_vram": {"value": 0, "unit": "GB"}}}]"#;
        let out =
            format!("cores 8\namd_smi_static {statics}\namd_smi_metric {metrics}\nlbprobe end\n");
        let p = parse_probe(&out).unwrap();
        let got: Vec<_> = p
            .gpus
            .iter()
            .map(|g| {
                (
                    g.index,
                    g.vendor,
                    g.name.as_str(),
                    g.mem_mb,
                    g.mem_used_mb,
                    g.util,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (0, GpuVendor::Amd, "AMD Instinct MI300X", 196592, 283, 42),
                (1, GpuVendor::Amd, "AMD GPU", 196608, 0, 0)
            ]
        );
        // ROCm 6.0: strings with units. ROCm 6.4+: wrapped in gpu_data.
        let statics =
            r#"{"gpu_data": [{"gpu": 0, "asic": {"market_name": "Radeon RX 7900 XTX"}}]}"#;
        let metrics = r#"{"gpu_data": [{"gpu": 0, "usage": {"gfx_activity": "7 %"}, "mem_usage": {"total_vram": "24560 MB", "used_vram": "1024 MB"}}]}"#;
        let p = parse_probe(&format!(
            "cores 8\namd_smi_static {statics}\namd_smi_metric {metrics}\nlbprobe end\n"
        ))
        .unwrap();
        assert_eq!(
            p.gpus,
            [Gpu {
                index: 0,
                vendor: GpuVendor::Amd,
                name: "Radeon RX 7900 XTX".into(),
                mem_mb: 24560,
                mem_used_mb: 1024,
                util: 7,
            }]
        );
        // Only the static call answered: the GPU counts, size unknown.
        let p = parse_probe(&format!("cores 8\namd_smi_static {statics}\nlbprobe end\n")).unwrap();
        assert_eq!((p.gpus.len(), p.gpus[0].mem_mb), (1, 0));
    }

    #[test]
    fn nvidia_and_amd_on_one_host() {
        let out = format!(
            "cores 8\ngpu 0, NVIDIA RTX A2000, 6138, 0, 0\nrocm_smi {ROCM_SMI_5}\nlbprobe end\n"
        );
        let p = parse_probe(&out).unwrap();
        let got: Vec<_> = p.gpus.iter().map(|g| (g.vendor, g.index)).collect();
        assert_eq!(got, [(GpuVendor::Nvidia, 0), (GpuVendor::Amd, 0)]);
    }

    /// A dir holding an executable `name` that runs `body`.
    fn fake_bin(tag: &str, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lb-probe-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(name);
        std::fs::write(&f, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    #[test]
    fn probe_script_reads_rocm_smi() {
        // Pretty-printed over several lines, with CRLF: the probe joins it.
        let pretty = ROCM_SMI_6.replace(", ", ",\r\n  ");
        let dir = fake_bin("rocm", "rocm-smi", &format!("cat <<'EOF'\n{pretty}\nEOF"));
        let p = run_linux_probe(dir.to_str().unwrap(), &[]);
        let amd: Vec<_> = p
            .gpus
            .iter()
            .filter(|g| g.vendor == GpuVendor::Amd)
            .collect();
        assert_eq!(amd.len(), 2, "{p:?}");
        assert_eq!((amd[0].index, amd[0].util), (0, 100));
        std::fs::remove_dir_all(&dir).unwrap();
        // amd-smi only: both calls run.
        let dir = fake_bin(
            "amdsmi",
            "amd-smi",
            r#"case "$1" in static) echo '[{"gpu": 0, "asic": {"market_name": "AMD Radeon PRO W7900"}}]';; metric) echo '[{"gpu": 0, "mem_usage": {"total_vram": {"value": 49136, "unit": "MB"}}}]';; esac"#,
        );
        let p = run_linux_probe(dir.to_str().unwrap(), &[]);
        let amd: Vec<_> = p
            .gpus
            .iter()
            .filter(|g| g.vendor == GpuVendor::Amd)
            .collect();
        assert_eq!(amd.len(), 1, "{p:?}");
        assert_eq!(
            (amd[0].name.as_str(), amd[0].mem_mb),
            ("AMD Radeon PRO W7900", 49136)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gpu_probe_runs_without_nvidia_smi() {
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "PATH=/nonexistent:/usr/bin:/bin; {}",
                probe_script(Os::Linux, "/nonexistent/lb", &[])
            ))
            .output()
            .unwrap();
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert!(p.gpus.is_empty());
        // The base dir doesn't exist: its nearest parent (/) is measured.
        let (free, total) = (p.disk_free_mb.unwrap(), p.disk_total_mb.unwrap());
        assert!(total > 0 && free <= total, "{free} {total}");
        // The real /proc/meminfo: total and free both read.
        assert!(p.mem_total_mb > 0 && p.mem_free_mb > 0, "{p:?}");
        assert!(p.mem_free_mb <= p.mem_total_mb);
        // CPU pressure is read where the kernel has PSI.
        let psi = std::fs::read_to_string("/proc/pressure/cpu").is_ok();
        assert_eq!(p.cpu_pressure.is_some(), psi, "{p:?}");
        assert!(p.load1.is_some());
    }

    #[tokio::test]
    async fn measures_local_disk() {
        let (free, total) = local_disk(std::path::Path::new("/")).await.unwrap();
        assert!(total > 0 && free <= total);
    }

    #[test]
    fn parses_disk() {
        let p = parse_probe("cores 2\ndisk_kb 1048576 4194304\r\nlbprobe end\n").unwrap();
        assert_eq!((p.disk_free_mb, p.disk_total_mb), (Some(1024), Some(4096)));
        let p = parse_probe("cores 2\ndisk_kb x\nlbprobe end\n").unwrap();
        assert_eq!(p.disk_free_mb, None);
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
    fn parses_tools() {
        let out = "cores 4\ntool cargo\r\ntool node\ntool cargo\ntool a;b\ntool \nlbprobe end\n";
        assert_eq!(parse_probe(out).unwrap().tools, ["cargo", "node"]);
        assert!(
            parse_probe("cores 2\nlbprobe end\n")
                .unwrap()
                .tools
                .is_empty()
        );
    }

    /// Run the Linux probe with `PATH` set to `path` and these tools.
    fn run_linux_probe(path: &str, tools: &[&str]) -> ProbeResult {
        let tools: Vec<String> = tools.iter().map(|t| t.to_string()).collect();
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "PATH={path}:/usr/bin:/bin; {}",
                probe_script(Os::Linux, "/nonexistent/lb", &tools)
            ))
            .output()
            .unwrap();
        parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap()
    }

    #[test]
    fn tool_probe_finds_tools_on_path() {
        let dir = std::env::temp_dir().join(format!("lb-probe-tools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("lbfaketool");
        std::fs::write(&fake, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = run_linux_probe(
            dir.to_str().unwrap(),
            &["lbfaketool", "lb-no-such-tool", "bash"],
        );
        assert_eq!(p.tools, ["lbfaketool", "bash"]);
        // Not on PATH, not found.
        let p = run_linux_probe("/nonexistent", &["lbfaketool"]);
        assert!(p.tools.is_empty());
        // The Microsoft Store's python3 stand-in doesn't count; a real
        // python3 installed from the Store (also in WindowsApps) does.
        let apps = dir.join("WindowsApps");
        std::fs::create_dir_all(&apps).unwrap();
        let stub = dir.join("AppInstallerPythonRedirector.exe");
        std::fs::copy(&fake, &stub).unwrap();
        std::os::unix::fs::symlink(&stub, apps.join("python3")).unwrap();
        std::os::unix::fs::symlink(&fake, apps.join("lbfaketool")).unwrap();
        let p = run_linux_probe(apps.to_str().unwrap(), &["python3", "lbfaketool"]);
        assert_eq!(p.tools, ["lbfaketool"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scripts_are_wrapped() {
        for os in [Os::Linux, Os::Windows] {
            let s = probe_script(os, "~/.loadbearer", &[]);
            assert!(!s.contains("for t in"), "no tool loop without tools");
            let t = probe_script(
                os,
                "~/.loadbearer",
                &["cargo".into(), "x;rm".into(), "node".into()],
            );
            assert!(
                t.contains("for t in cargo node; do") && !t.contains('@'),
                "{t}"
            );
            assert!(s.contains("nvidia-smi") && s.contains("rocm-smi"));
            assert!(!s.contains("@GPU@") && !s.contains("@DISK@"));
            assert!(s.contains("\"$HOME\"/$'.loadbearer'"));
            assert!(s.starts_with("main() {"));
            assert!(s.trim_end().ends_with("main </dev/null 2>&1"));
        }
    }
}
