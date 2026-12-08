//! The `lb` command line. Never interactive (except `lb init` at a terminal); `--json` everywhere.

use crate::api::{
    GpuInfo, GpuVendor, HostInfo, HostStatus, Job, JobSpec, JobState, MAX_WAIT_MS, Priority,
    SECRET_MASK, Secrets, WatchItem,
};
use crate::client::{Client, ClientError};
use crate::config::{self, Config};
use crate::scheduler::{self, Demand, GpuView};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const GUIDE: &str = include_str!("../docs/AGENT_GUIDE.md");

/// Stable exit codes (also documented in docs/AGENT_GUIDE.md).
pub mod exit {
    pub const OK: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const UNREACHABLE: i32 = 69;
    pub const NO_HOST: i32 = 76;
    pub const CONFIG: i32 = 78;
    pub const TIMED_OUT: i32 = 124;
    pub const CANCELLED: i32 = 130;
    pub const LOST: i32 = 255;
}

const OUTPUT_TAIL: usize = 64 * 1024;

const EX_MAIN: &str = "\
Examples:
  lb run -- 'cargo test'                       run one job, stream output, pass its exit code through
  lb each -- 'uname -a'                        run once on every online machine
  lb shard --auto -- './sim --part $LB_SHARD'  split a simulation over all free slots

Agents: run `lb guide` for the full cheat sheet (recipes, exit codes, JSON shapes).";

#[derive(Parser, Debug)]
#[command(
    name = "lb",
    version = crate::version::VERSION,
    about = "loadbearer: run CI jobs and simulations across your machines over SSH, split by capacity",
    after_help = EX_MAIN,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Print machine-readable JSON on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Config file [default: ~/.config/loadbearer/config.toml]
    #[arg(long, global = true, env = "LB_CONFIG", value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Daemon URL [default: from the config's `listen`]
    #[arg(long, global = true, env = "LB_URL", value_name = "URL")]
    pub url: Option<String>,
    /// Bearer token [default: from the config]
    #[arg(long, global = true, env = "LB_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// First-run setup: write a config, install and start the daemon's systemd user service, run the checks.
    #[command(
        after_help = "Examples:\n  lb init                                   # asks which ~/.ssh/config machines to add\n  lb init --yes --host pc=my-desktop --host laptop=my-laptop:windows\n  lb init --keep-config                     # only (re)install and start the service\n\nEach --host is [NAME=]ALIAS[:linux|:windows]. Without :OS, lb asks the machine over ssh.\nExits 0 once the config and service are in place; the checks after it are a report."
    )]
    Init(InitArgs),
    /// Run the coordinator daemon (normally via systemd: loadbearer.service).
    #[command(
        after_help = "Examples:\n  lb serve\n  RUST_LOG=debug lb serve --config ./config.toml"
    )]
    Serve,
    /// Restart the daemon, keeping running jobs; report which ones it picked back up.
    #[command(
        after_help = "Examples:\n  lb restart\n  lb restart --json\n\nUnder the systemd user service (`lb init`) it runs `systemctl --user restart loadbearer`,\nwhich keeps running jobs and the --secret values of queued ones, waits for the new daemon\nand lists the running jobs it couldn't pick back up. A unit from an older lb is refused\n(exit 78: run `lb init --keep-config`). A daemon run another way (`lb serve` in a\nterminal) isn't touched: it says what to do and exits 1."
    )]
    Restart,
    /// Run one job and stream its output; exits with the job's exit code.
    #[command(
        after_help = "Examples:\n  lb run -- 'cargo test --release'\n  lb run --here -- 'cargo test'          # your working tree, uncommitted changes included\n  lb run --repo https://github.com/me/app.git --rev main --requires cargo --timeout 30m -- 'cargo test'\n  lb run --detach --name nightly -- './bench.sh'"
    )]
    Run(RunArgs),
    /// Run every line of a file (or - for stdin) as a job; wait and summarise.
    #[command(
        after_help = "Examples:\n  lb batch jobs.txt\n  printf 'make lint\\nmake test\\n' | lb batch -\n  lb batch --json -q --requires linux jobs.txt"
    )]
    Batch(BatchArgs),
    /// Run N copies of a command with LB_SHARD=0..N-1 and LB_SHARDS=N.
    #[command(
        after_help = "Examples:\n  lb shard -n 8 -- './sim --part $LB_SHARD --of $LB_SHARDS'\n  lb shard --auto -- 'echo $LB_HOST $(uname -s); sleep 5'\n  lb shard -n 40 --timeout 2h -q --json -- 'python sim.py --seed $LB_SHARD'"
    )]
    Shard(ShardArgs),
    /// Run a command once on every online, enabled machine.
    #[command(
        after_help = "Examples:\n  lb each -- 'uname -a'\n  lb each --requires windows -- 'systeminfo | head -5'\n  lb each --json -- 'df -h ~'"
    )]
    Each(EachArgs),
    /// List recent jobs, or show one job.
    #[command(
        after_help = "Examples:\n  lb status\n  lb status --all\n  lb status 1a2b3c4d --json"
    )]
    Status(StatusArgs),
    /// Show machines: status, cores, free slots, load.
    #[command(after_help = "Examples:\n  lb hosts\n  lb hosts --json")]
    Hosts,
    /// Copy a job's --out files here (for jobs started with --detach); waits for the job.
    #[command(after_help = "Examples:\n  lb fetch 1a2b3c4d\n  lb fetch 1a2b3c4d --out-dir results")]
    Fetch(FetchArgs),
    /// Print a job's output; -f follows it until the job ends.
    #[command(after_help = "Examples:\n  lb logs 1a2b3c4d\n  lb logs 1a2b3c4d -f")]
    Logs(LogsArgs),
    /// Cancel jobs: queued jobs are dropped, running ones killed (whole process tree).
    #[command(after_help = "Examples:\n  lb cancel 1a2b3c4d\n  lb cancel 1a2b3c4d 5e6f7a8b")]
    Cancel {
        #[arg(required = true, value_name = "JOB_ID")]
        ids: Vec<String>,
    },
    /// Stop giving new jobs to a host (running jobs finish). It stays
    /// drained across daemon restarts until `lb enable`.
    #[command(after_help = "Examples:\n  lb drain laptop")]
    Drain { host: String },
    /// Give a drained host jobs again.
    #[command(after_help = "Examples:\n  lb enable laptop")]
    Enable { host: String },
    /// Print the agent cheat sheet (Markdown).
    #[command(
        visible_alias = "agent-help",
        after_help = "Examples:\n  lb guide\n  lb agent-help"
    )]
    Guide,
    /// Check config, daemon, hosts, PATH and agent setup; print exact fixes.
    #[command(after_help = "Examples:\n  lb doctor\n  lb doctor --json")]
    Doctor,
    /// Install the loadbearer skill and instructions for AI agents (idempotent).
    #[command(
        after_help = "Examples:\n  lb setup-agents\n  lb setup-agents --target claude --target codex\n  lb setup-agents --dry-run --json"
    )]
    SetupAgents(SetupArgs),
    /// Lend Google Colab runtimes (GPU or CPU) to lb as hosts.
    #[command(
        subcommand,
        after_help = "Examples:\n  lb colab setup\n  lb colab secret\n  lb colab notebook -o loadbearer-colab.ipynb"
    )]
    Colab(ColabCmd),
    /// Print a shell completion script to stdout.
    #[command(
        after_help = "Examples:\n  lb completions bash > ~/.local/share/bash-completion/completions/lb\n  lb completions zsh > ~/.zfunc/_lb\n  lb completions fish > ~/.config/fish/completions/lb.fish"
    )]
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Print the lb(1) man page (roff), or write it and one page per subcommand to a dir.
    #[command(
        hide = true,
        after_help = "Examples:\n  lb man | man -l -\n  lb man --dir ~/.local/share/man/man1"
    )]
    Man {
        /// Write lb.1 and lb-<command>.1 here (created if missing) instead of printing lb.1.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ColabCmd {
    /// Make keys, allow the tunnel in authorized_keys, add the host to the config, write the notebook.
    #[command(
        after_help = "Examples:\n  lb colab setup\n  lb colab setup --name colab2\n  lb colab setup --connect box.example.com:22"
    )]
    Setup(ColabSetupArgs),
    /// Print the LB_COLAB secret to paste into Colab Secrets (holds private keys).
    #[command(after_help = "Examples:\n  lb colab secret")]
    Secret,
    /// Write the Colab notebook that lends a runtime to lb.
    #[command(
        after_help = "Examples:\n  lb colab notebook -o loadbearer-colab.ipynb\n  lb colab notebook --name colab2 -o colab2.ipynb"
    )]
    Notebook {
        /// Host name the notebook connects as.
        #[arg(long, default_value = "colab")]
        name: String,
        /// Output file.
        #[arg(short, long, default_value = "loadbearer-colab.ipynb")]
        output: PathBuf,
    },
}

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Add a machine by its ~/.ssh/config alias: [NAME=]ALIAS[:linux|:windows] (repeatable).
    #[arg(long, value_parser = crate::init::parse_host_arg, value_name = "[NAME=]ALIAS[:OS]")]
    pub host: Vec<crate::init::HostArg>,
    /// Name for this machine in lb [default: its hostname].
    #[arg(long, value_name = "NAME")]
    pub local_name: Option<String>,
    /// Leave this machine out of the hosts (it then only runs the daemon).
    #[arg(long, conflicts_with = "local_name")]
    pub no_local: bool,
    /// Don't ask anything: add only this machine and the --host machines.
    #[arg(short, long)]
    pub yes: bool,
    /// Replace an existing config.
    #[arg(long)]
    pub force: bool,
    /// Keep an existing config; only install and start the service.
    #[arg(long, conflicts_with_all = ["force", "host", "local_name", "no_local"])]
    pub keep_config: bool,
    /// Don't install or start the systemd user service.
    #[arg(long)]
    pub no_service: bool,
}

#[derive(Args, Debug)]
pub struct ColabSetupArgs {
    /// Host name in lb (also the tag jobs use: --requires NAME).
    #[arg(long, default_value = "colab")]
    pub name: String,
    /// Loopback port the runtime's tunnel lands on [default: next free from 22001].
    #[arg(long)]
    pub port: Option<u16>,
    /// HOST[:PORT] where Colab reaches this machine's sshd [default: its public IPv4, port 22].
    #[arg(long, value_name = "HOST[:PORT]")]
    pub connect: Option<String>,
    /// Login on this machine for the tunnel [default: $USER].
    #[arg(long)]
    pub user: Option<String>,
    /// authorized_keys file to allow the tunnel key in.
    #[arg(long, value_name = "PATH", default_value = "~/.ssh/authorized_keys")]
    pub authorized_keys: String,
}

#[derive(Args, Debug, Clone, Default)]
pub struct JobOpts {
    /// Host tag the job needs (repeatable or comma-separated). OS and host names are
    /// tags, and so are tools found on the host's PATH (e.g. cargo, python3, docker).
    #[arg(long, value_delimiter = ',', value_name = "TAG")]
    pub requires: Vec<String>,
    /// Slots each job needs (the job sees the number in LB_CPUS).
    #[arg(long, value_name = "N")]
    pub cpus: Option<u32>,
    /// GPUs each job needs: N whole ones to itself, or a share of one below 1
    /// (e.g. 0.5) that other shared jobs may use too. Sets LB_GPUS and
    /// CUDA_VISIBLE_DEVICES (NVIDIA) or ROCR_VISIBLE_DEVICES (AMD).
    #[arg(long, value_parser = parse_gpus, value_name = "N")]
    pub gpus: Option<f64>,
    /// RAM each job needs free on its host (e.g. 512M, 4G).
    #[arg(long, value_parser = parse_size, value_name = "SIZE")]
    pub mem: Option<u64>,
    /// GPU memory each job needs (e.g. 10G). With whole --gpus: only GPUs that
    /// big. Alone or with a share: shares a GPU that has this much free.
    #[arg(long, value_parser = parse_size, value_name = "SIZE")]
    pub gpu_mem: Option<u64>,
    /// Kill a job after it has run this long (e.g. 90, 90s, 10m, 2h).
    #[arg(long, value_parser = parse_duration, value_name = "DURATION")]
    pub timeout: Option<u64>,
    /// Fail a job if no host has taken it after this long.
    #[arg(long, value_parser = parse_duration, value_name = "DURATION")]
    pub queue_timeout: Option<u64>,
    /// Git repository to check out into the job's directory.
    #[arg(long, value_name = "URL")]
    pub repo: Option<String>,
    /// Send this git working tree (with uncommitted and untracked files) and run in it.
    #[arg(long, conflicts_with = "repo")]
    pub here: bool,
    /// Copy files matching GLOB (from where the job started) back when it ends (repeatable).
    #[arg(long, value_name = "GLOB")]
    pub out: Vec<String>,
    /// Where --out files go [default: .]. batch/shard/each use a subdir per job.
    #[arg(long, value_name = "DIR", requires = "out")]
    pub out_dir: Option<PathBuf>,
    /// Branch, tag or commit to check out (with --repo).
    #[arg(long, requires = "repo", value_name = "REV")]
    pub rev: Option<String>,
    /// Share LB_CACHE (a dir kept between jobs) under this name [default: per --repo].
    #[arg(long, value_name = "NAME")]
    pub cache_key: Option<String>,
    /// Environment variable for the job (repeatable).
    #[arg(long = "env", value_parser = parse_env, value_name = "K=V")]
    pub env: Vec<(String, String)>,
    /// Environment variable the daemon never saves or shows (repeatable).
    /// NAME alone takes the value from your environment.
    #[arg(long = "secret", value_parser = parse_secret, value_name = "NAME[=V]")]
    pub secret: Vec<SecretArg>,
    /// Job name shown in listings.
    #[arg(long)]
    pub name: Option<String>,
    /// Reruns after a lost connection [default: config max_retries]. A daemon restart that finds the job gone reruns it without using one, up to 3 times.
    #[arg(long, value_name = "N")]
    pub retries: Option<u32>,
    /// Queue priority: higher-priority jobs start first [default: normal].
    #[arg(long, value_enum, value_name = "LEVEL")]
    pub priority: Option<Priority>,
}

impl JobOpts {
    pub fn spec(&self, command: String) -> JobSpec {
        JobSpec {
            command,
            name: self.name.clone(),
            cpus: self.cpus,
            gpus: self.gpus,
            mem_mb: self.mem,
            gpu_mem_mb: self.gpu_mem,
            requires: self.requires.clone(),
            env: self.env.iter().cloned().collect::<BTreeMap<_, _>>(),
            secrets: Secrets(
                self.secret
                    .iter()
                    .map(|s| (s.name.clone(), s.value.clone()))
                    .collect(),
            ),
            repo: self.repo.clone(),
            rev: self.rev.clone(),
            cache_key: self.cache_key.clone(),
            out: self.out.clone(),
            timeout_secs: self.timeout,
            queue_timeout_secs: self.queue_timeout,
            retries: self.retries,
            priority: self.priority,
            ..Default::default()
        }
    }
}

#[derive(Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    pub job: JobOpts,
    /// Print the job id and return without waiting.
    #[arg(long)]
    pub detach: bool,
    /// The command (one quoted string is best).
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CMD"
    )]
    pub cmd: Vec<String>,
}

#[derive(Args, Debug)]
pub struct BatchArgs {
    #[command(flatten)]
    pub job: JobOpts,
    /// Don't stream job output.
    #[arg(short, long)]
    pub quiet: bool,
    /// File with one command per line ('-' for stdin). Blank lines and # comments are skipped.
    pub file: PathBuf,
}

#[derive(Args, Debug)]
pub struct ShardArgs {
    #[command(flatten)]
    pub job: JobOpts,
    /// Number of shards.
    #[arg(
        short = 'n',
        long,
        required_unless_present = "auto",
        conflicts_with = "auto"
    )]
    pub shards: Option<u32>,
    /// Use as many shards as there are free slots right now.
    #[arg(long)]
    pub auto: bool,
    /// Don't stream job output.
    #[arg(short, long)]
    pub quiet: bool,
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CMD"
    )]
    pub cmd: Vec<String>,
}

#[derive(Args, Debug)]
pub struct EachArgs {
    #[command(flatten)]
    pub job: JobOpts,
    /// Don't stream job output.
    #[arg(short, long)]
    pub quiet: bool,
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CMD"
    )]
    pub cmd: Vec<String>,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Show all kept jobs, not just the last 30.
    #[arg(long)]
    pub all: bool,
    /// Show one job in detail.
    pub id: Option<String>,
}

#[derive(Args, Debug)]
pub struct FetchArgs {
    pub id: String,
    /// Where the files go.
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub out_dir: PathBuf,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    pub id: String,
    /// Keep printing until the job ends.
    #[arg(short, long)]
    pub follow: bool,
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Only these targets (repeatable). Default: every target found on this machine.
    #[arg(long, value_name = "NAME")]
    pub target: Vec<String>,
    /// Show what would change without writing.
    #[arg(long)]
    pub dry_run: bool,
    /// List the known targets and exit.
    #[arg(long)]
    pub list: bool,
}

pub fn parse_duration(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last() {
        Some((i, 's')) => (&s[..i], 1),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 'h')) => (&s[..i], 3600),
        Some((i, 'd')) => (&s[..i], 86400),
        _ => (s, 1),
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| n * mult)
        .ok_or_else(|| format!("{s:?} is not a duration like 90, 90s, 10m, 2h"))
}

/// A memory size in MiB: `512M`, `4G`, `1.5G`, `2T` (also `4GB`, `4GiB`).
/// Units are binary; a bare number is rejected so `4` can't mean 4 MiB.
/// `--gpus`: a whole number, or a share of one GPU below 1.
fn parse_gpus(s: &str) -> Result<f64, String> {
    let bad = || format!("{s:?} is not a GPU count like 1 or 2, or a share of one GPU like 0.5");
    let g: f64 = s.trim().parse().map_err(|_| bad())?;
    if !g.is_finite() || g < 0.0 || (g >= 1.0 && g.fract() != 0.0) || g > 1024.0 {
        return Err(bad());
    }
    if g > 0.0 && g < 0.001 {
        return Err(format!("{s:?}: a GPU share must be at least 0.001"));
    }
    Ok(g)
}

pub fn parse_size(s: &str) -> Result<u64, String> {
    let bad = || format!("{s:?} is not a size like 512M, 4G or 1.5G");
    let t = s.trim().to_ascii_uppercase();
    let t = t
        .strip_suffix("IB")
        .or_else(|| t.strip_suffix('B'))
        .unwrap_or(&t);
    let (num, mult) = match t.char_indices().last() {
        Some((i, 'K')) => (&t[..i], 1.0 / 1024.0),
        Some((i, 'M')) => (&t[..i], 1.0),
        Some((i, 'G')) => (&t[..i], 1024.0),
        Some((i, 'T')) => (&t[..i], 1024.0 * 1024.0),
        _ => return Err(bad()),
    };
    let n: f64 = num.trim().parse().map_err(|_| bad())?;
    if !n.is_finite() || n <= 0.0 {
        return Err(bad());
    }
    Ok((n * mult).ceil() as u64)
}

fn parse_env(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
        _ => Err(format!("{s:?} must look like KEY=VALUE")),
    }
}

/// One `--secret`. `Debug` hides the value.
#[derive(Clone)]
pub struct SecretArg {
    pub name: String,
    value: String,
}

impl std::fmt::Debug for SecretArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}={SECRET_MASK}", self.name)
    }
}

/// `NAME=VALUE`, or `NAME` to take the value from this environment.
/// `NAME=VALUE` never fails here, because clap's error would quote the
/// value; the daemon checks the name.
fn parse_secret(s: &str) -> Result<SecretArg, String> {
    let (name, value) = match s.split_once('=') {
        Some((k, v)) => (k, v.to_string()),
        None => {
            let v = std::env::var_os(s).ok_or_else(|| {
                format!("{s:?} is not set in this environment: export it, or pass NAME=VALUE")
            })?;
            let v = v
                .into_string()
                .map_err(|_| format!("the value of {s:?} is not UTF-8"))?;
            (s, v)
        }
    };
    Ok(SecretArg {
        name: name.to_string(),
        value,
    })
}

/// Error with a fixed exit code.
#[derive(Debug)]
pub struct Fail {
    pub code: i32,
    pub msg: String,
}

impl Fail {
    pub fn new(code: i32, msg: impl Into<String>) -> Fail {
        Fail {
            code,
            msg: msg.into(),
        }
    }
}

impl From<ClientError> for Fail {
    fn from(e: ClientError) -> Fail {
        let code = match &e {
            ClientError::Unreachable { .. } => exit::UNREACHABLE,
            ClientError::Api { code, .. } if code == "no_eligible_host" => exit::NO_HOST,
            ClientError::Api { code, .. } if code == "unauthorized" => exit::CONFIG,
            _ => exit::FAILED,
        };
        Fail::new(code, e.to_string())
    }
}

pub(crate) type R<T> = Result<T, Fail>;

pub struct Ctx {
    pub json: bool,
    pub config_path: PathBuf,
    pub url: Option<String>,
    pub token: Option<String>,
}

impl Ctx {
    /// Config if the file exists; defaults otherwise. A broken file is an error.
    pub fn load_config(&self) -> R<Option<Config>> {
        if !self.config_path.exists() {
            return Ok(None);
        }
        Config::load(&self.config_path).map(Some).map_err(|e| {
            Fail::new(
                exit::CONFIG,
                format!(
                    "config error: {e:#}\nFix: correct {} (see `lb doctor`).",
                    self.config_path.display()
                ),
            )
        })
    }

    pub fn client(&self) -> R<Client> {
        let cfg = self.load_config()?;
        let url = match &self.url {
            Some(u) => u.clone(),
            None => {
                let listen = cfg
                    .as_ref()
                    .map(|c| c.listen)
                    .unwrap_or_else(|| config::DEFAULT_LISTEN.parse().expect("valid"));
                let host = if listen.ip().is_unspecified() {
                    "127.0.0.1".to_string()
                } else {
                    listen.ip().to_string()
                };
                format!("http://{host}:{}", listen.port())
            }
        };
        let token = self
            .token
            .clone()
            .or_else(|| cfg.as_ref().and_then(|c| c.token.clone()));
        Ok(Client::new(&url, token))
    }
}

/// Entry point used by main.rs. Returns the process exit code.
pub fn main() -> i32 {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() {
                exit::USAGE
            } else {
                exit::OK
            };
            let _ = e.print();
            return code;
        }
    };
    // The daemon wants every core; a client command is one thread's work.
    let mut rt = match cli.cmd {
        Cmd::Serve => tokio::runtime::Builder::new_multi_thread(),
        _ => tokio::runtime::Builder::new_current_thread(),
    };
    let rt = rt.enable_all().build().expect("tokio runtime");
    rt.block_on(run_cli(cli))
}

pub async fn run_cli(cli: Cli) -> i32 {
    let ctx = Ctx {
        json: cli.json,
        config_path: cli
            .config
            .clone()
            .unwrap_or_else(config::default_config_path),
        url: cli.url.clone(),
        token: cli.token.clone(),
    };
    let res = match cli.cmd {
        Cmd::Serve => serve(&ctx).await,
        Cmd::Init(a) => crate::init::run(&ctx, a).await,
        Cmd::Restart => crate::restart::run(&ctx).await,
        Cmd::Run(a) => run(&ctx, a).await,
        Cmd::Batch(a) => batch(&ctx, a).await,
        Cmd::Shard(a) => shard(&ctx, a).await,
        Cmd::Each(a) => each(&ctx, a).await,
        Cmd::Status(a) => status(&ctx, a).await,
        Cmd::Hosts => hosts(&ctx).await,
        Cmd::Logs(a) => logs(&ctx, a).await,
        Cmd::Fetch(a) => fetch(&ctx, a).await,
        Cmd::Cancel { ids } => cancel(&ctx, ids).await,
        Cmd::Drain { host } => set_host(&ctx, &host, false).await,
        Cmd::Enable { host } => set_host(&ctx, &host, true).await,
        Cmd::Guide => {
            if ctx.json {
                print_json(&serde_json::json!({ "guide": GUIDE }));
            } else {
                print!("{GUIDE}");
            }
            Ok(exit::OK)
        }
        Cmd::Doctor => Ok(crate::doctor::run(&ctx).await),
        Cmd::SetupAgents(a) => crate::agents::run(&ctx, a),
        Cmd::Colab(c) => colab(&ctx, c),
        Cmd::Completions { shell } => {
            completions(shell, &mut std::io::stdout());
            Ok(exit::OK)
        }
        Cmd::Man { dir } => man(&ctx, dir),
    };
    match res {
        Ok(code) => code,
        Err(f) => {
            if ctx.json {
                print_json(&serde_json::json!({ "error": f.msg, "exit_code": f.code }));
            } else {
                eprintln!("lb: {}", f.msg);
            }
            f.code
        }
    }
}

/// Write `shell`'s completion script for `lb`. Host names and job ids are not
/// completed: they live in the daemon, and clap's dynamic completion is unstable.
pub fn completions(shell: clap_complete::Shell, out: &mut dyn Write) {
    clap_complete::generate(shell, &mut Cli::command(), "lb", out);
}

/// Write the `lb(1)` man page. Built from the clap definitions at run time, so a
/// prebuilt binary carries its own page and it never drifts from `--help`.
pub fn man_page(out: &mut dyn Write) -> std::io::Result<()> {
    clap_mangen::Man::new(Cli::command()).render(out)
}

/// Write `lb.1` and one `lb-<command>.1` page per visible subcommand into `dir`.
pub fn man_pages_to(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    clap_mangen::generate_to(Cli::command(), dir)
}

fn man(ctx: &Ctx, dir: Option<PathBuf>) -> R<i32> {
    let fail = |e: std::io::Error| Fail::new(exit::FAILED, format!("cannot write man pages: {e}"));
    let Some(dir) = dir else {
        man_page(&mut std::io::stdout()).map_err(fail)?;
        return Ok(exit::OK);
    };
    man_pages_to(&dir).map_err(fail)?;
    if ctx.json {
        print_json(&serde_json::json!({ "dir": dir }));
    } else {
        println!("wrote man pages to {}", dir.display());
    }
    Ok(exit::OK)
}

fn colab(ctx: &Ctx, c: ColabCmd) -> R<i32> {
    let fail = |e: anyhow::Error| Fail::new(exit::FAILED, format!("{e:#}"));
    match c {
        ColabCmd::Setup(a) => {
            let r = crate::colab::setup(&crate::colab::SetupOpts {
                name: a.name.clone(),
                port: a.port,
                connect: a.connect,
                user: a.user,
                authorized_keys: config::expand_tilde(&a.authorized_keys),
                config_path: ctx.config_path.clone(),
            })
            .map_err(fail)?;
            if ctx.json {
                print_json(&serde_json::json!({
                    "name": a.name, "port": r.port, "dir": r.dir, "notebook": r.notebook,
                    "connect": format!("{}:{}", r.dial.host, r.dial.ssh_port),
                    "user": r.dial.user, "added_host": r.added_host,
                }));
                return Ok(exit::OK);
            }
            println!(
                "Colab host {} set up: runtimes dial {}@{}:{} and land on 127.0.0.1:{}.",
                a.name, r.dial.user, r.dial.host, r.dial.ssh_port, r.port
            );
            println!(
                "- keys and files: {}\n- {}: the tunnel key may only open its port and close a stale tunnel",
                r.dir.display(),
                a.authorized_keys
            );
            if r.added_host {
                println!(
                    "- added [[host]] {} to {}",
                    a.name,
                    ctx.config_path.display()
                );
            }
            println!(
                "\nNext:\n  1. lb restart\n  2. Open {} in Colab (File > Upload notebook) and pick a GPU or CPU runtime.\n  3. In Colab Secrets (key icon) add LB_COLAB = the output of `lb colab secret`, with notebook access on.\n  4. Run the cell, then: lb run --requires {} --gpus 1 -- nvidia-smi",
                r.notebook.display(),
                a.name
            );
            Ok(exit::OK)
        }
        ColabCmd::Secret => {
            let s = crate::colab::secret(&ctx.config_path).map_err(fail)?;
            if ctx.json {
                print_json(&serde_json::json!({ "name": "LB_COLAB", "value": s }));
            } else {
                println!("{s}");
            }
            Ok(exit::OK)
        }
        ColabCmd::Notebook { name, output } => {
            if !config::is_safe_name(&name) {
                return Err(Fail::new(exit::USAGE, format!("bad host name {name:?}")));
            }
            std::fs::write(&output, crate::colab::notebook_json(&name)).map_err(|e| {
                Fail::new(
                    exit::FAILED,
                    format!("cannot write {}: {e}", output.display()),
                )
            })?;
            if ctx.json {
                print_json(&serde_json::json!({ "notebook": output }));
            } else {
                println!("wrote {}", output.display());
            }
            Ok(exit::OK)
        }
    }
}

pub fn print_json<T: Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).expect("serializable"));
}

fn join_cmd(cmd: &[String]) -> String {
    cmd.join(" ")
}

async fn serve(ctx: &Ctx) -> R<i32> {
    if cfg!(windows) {
        return Err(Fail::new(
            exit::USAGE,
            "lb serve (the daemon) needs Linux; on Windows run it in WSL or on another machine.\nFix: point this client at it with --url or LB_URL (and --token or LB_TOKEN).".to_string(),
        ));
    }
    // No colour codes in the journal, so `grep job=ID` finds a job's lines.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .try_init();
    let cfg = ctx.load_config()?.ok_or_else(|| {
        Fail::new(
            exit::CONFIG,
            format!(
                "no config at {}.\nFix: run `lb init` to write one.",
                ctx.config_path.display()
            ),
        )
    })?;
    crate::server::serve(cfg)
        .await
        .map_err(|e| Fail::new(exit::CONFIG, format!("{e:#}")))?;
    Ok(exit::OK)
}

/// Exit code for a finished job.
pub fn job_exit_code(j: &Job) -> i32 {
    match j.state {
        JobState::Succeeded => 0,
        JobState::Failed => j.exit_code.unwrap_or(exit::FAILED),
        JobState::Cancelled => exit::CANCELLED,
        JobState::TimedOut => exit::TIMED_OUT,
        JobState::Error => match j.error_kind.as_deref() {
            Some("no_eligible_host") => exit::NO_HOST,
            _ => exit::LOST,
        },
        JobState::Queued | JobState::Running => exit::FAILED,
    }
}

/// A job as printed by --json: the job plus duration and (optionally) output.
#[derive(Serialize)]
struct JobOut<'a> {
    #[serde(flatten)]
    job: &'a Job,
    /// Always present, unlike `spec.priority`.
    priority: Priority,
    duration_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    /// `--out` files copied back, as local paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    out_files: Vec<String>,
}

impl<'a> JobOut<'a> {
    fn new(job: &'a Job, output: Option<String>) -> Self {
        JobOut {
            job,
            priority: job.spec.priority(),
            duration_secs: job.duration_secs(),
            output,
            out_files: Vec::new(),
        }
    }
}

/// Copy a finished job's `--out` files into `dir`; returns the local paths.
async fn fetch_out(ctx: &Ctx, c: &Client, job: &Job, dir: &Path) -> R<Vec<String>> {
    if job.out_bytes.is_none() {
        if !ctx.json && !job.spec.out.is_empty() && job.exit_code.is_some() {
            eprintln!(
                "lb: job {} sent no --out files back (see `lb logs {}`)",
                job.id, job.id
            );
        }
        return Ok(Vec::new());
    }
    let tar = c.out(&job.id).await?.ok_or_else(|| {
        Fail::new(
            exit::FAILED,
            format!(
                "the --out files of job {} are gone from the daemon (already fetched, or older than a day)",
                job.id
            ),
        )
    })?;
    let x = crate::outfiles::extract(&tar, dir).map_err(|e| {
        Fail::new(
            exit::FAILED,
            format!("cannot unpack the --out files of job {}: {e}", job.id),
        )
    })?;
    let _ = c.delete_out(&job.id).await;
    for s in &x.skipped {
        eprintln!("lb: skipped {s}");
    }
    if !ctx.json {
        eprintln!(
            "lb: copied {} file(s) ({}) from job {} to {}",
            x.files.len(),
            fmt_bytes(x.bytes),
            job.id,
            dir.display()
        );
    }
    Ok(x.files
        .iter()
        .map(|f| dir.join(f).display().to_string())
        .collect())
}

async fn fetch(ctx: &Ctx, a: FetchArgs) -> R<i32> {
    let c = ctx.client()?;
    let job = c.wait(&a.id).await?;
    let files = fetch_out(ctx, &c, &job, &a.out_dir).await?;
    if ctx.json {
        print_json(&serde_json::json!({ "id": job.id, "out_files": files }));
    }
    if files.is_empty() {
        return Err(Fail::new(
            exit::FAILED,
            format!("job {} has no --out files to fetch", job.id),
        ));
    }
    Ok(exit::OK)
}

/// Job output goes to stdout, or to stderr when stdout carries the JSON.
fn emit(json: bool, bytes: &[u8]) {
    if json {
        let _ = std::io::stderr().write_all(bytes);
    } else {
        let mut so = std::io::stdout();
        let _ = so.write_all(bytes);
        let _ = so.flush();
    }
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(OUTPUT_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

async fn read_all_log(c: &Client, id: &str) -> R<Vec<u8>> {
    let mut out = Vec::new();
    let mut off = 0;
    loop {
        let chunk = c.log(id, off).await?;
        let n = chunk.data.len();
        out.extend_from_slice(&chunk.data);
        // Keep memory bounded: only the tail matters for JSON output.
        if out.len() > 4 * OUTPUT_TAIL {
            out.drain(..out.len() - OUTPUT_TAIL);
        }
        off = chunk.next_offset;
        if n == 0 {
            return Ok(out);
        }
    }
}

fn fmt_secs(s: Option<f64>) -> String {
    match s {
        None => "-".into(),
        Some(s) if s < 60.0 => format!("{s:.1}s"),
        Some(s) if s < 3600.0 => format!("{:.0}m{:02.0}s", (s / 60.0).floor(), s % 60.0),
        Some(s) => format!("{:.0}h{:02.0}m", (s / 3600.0).floor(), (s % 3600.0) / 60.0),
    }
}

/// `--here`: snapshot the working tree, upload it once and point every job at it.
async fn send_here(ctx: &Ctx, c: &Client, opts: &JobOpts, specs: &mut [JobSpec]) -> R<()> {
    if !opts.here {
        return Ok(());
    }
    let cwd = std::env::current_dir().map_err(|e| {
        Fail::new(
            exit::FAILED,
            format!("cannot read the current directory: {e}"),
        )
    })?;
    let prep = crate::snapshot::prepare(&cwd).map_err(|e| Fail::new(exit::USAGE, e))?;
    // Snapshots change with every edit; keep LB_CACHE per local repository.
    let scope = format!(
        "here-{}",
        crate::script::repo_key(&prep.top.to_string_lossy())
    );
    match c.check_snapshot(&prep.commit, Some(&scope)).await? {
        crate::client::SnapshotCheck::Exists => {
            if !ctx.json {
                eprintln!(
                    "lb: using cached snapshot {} (unchanged)",
                    &prep.commit[..12]
                );
            }
        }
        crate::client::SnapshotCheck::Missing { base } => {
            let delta = base.as_deref().filter(|b| *b != prep.commit).and_then(|b| {
                crate::snapshot::pack(&prep.top, &prep.commit, Some(b))
                    .ok()
                    .map(|p| (b.to_string(), p))
            });
            let uploaded = if let Some((b, pack)) = delta {
                let len = pack.len() as u64;
                match c
                    .upload_snapshot(&prep.commit, pack, Some(&b), Some(&scope))
                    .await
                {
                    Ok(()) => {
                        if !ctx.json {
                            eprintln!(
                                "lb: sending working tree as snapshot {} ({} delta)",
                                &prep.commit[..12],
                                fmt_bytes(len)
                            );
                        }
                        true
                    }
                    Err(ClientError::Api { status: 409, .. }) => false,
                    Err(e) => return Err(e.into()),
                }
            } else {
                false
            };
            if !uploaded {
                let pack = crate::snapshot::pack(&prep.top, &prep.commit, None)
                    .map_err(|e| Fail::new(exit::USAGE, e))?;
                if !ctx.json {
                    eprintln!(
                        "lb: sending working tree as snapshot {} ({})",
                        &prep.commit[..12],
                        fmt_bytes(pack.len() as u64)
                    );
                }
                c.upload_snapshot(&prep.commit, pack, None, Some(&scope))
                    .await?;
            }
        }
    }
    let sub = prep.prefix.trim_end_matches('/');
    for s in specs {
        s.snapshot = Some(prep.commit.clone());
        s.cwd = (!sub.is_empty()).then(|| sub.to_string());
        s.cache_key.get_or_insert_with(|| scope.clone());
    }
    Ok(())
}

fn fmt_bytes(n: u64) -> String {
    match n {
        n if n < 1 << 10 => format!("{n} B"),
        n if n < 1 << 20 => format!("{:.1} KB", n as f64 / 1024.0),
        n => format!("{:.1} MB", n as f64 / (1 << 20) as f64),
    }
}

async fn run(ctx: &Ctx, a: RunArgs) -> R<i32> {
    let c = ctx.client()?;
    let mut spec = [a.job.spec(join_cmd(&a.cmd))];
    send_here(ctx, &c, &a.job, &mut spec).await?;
    let job = c.submit(&spec[0]).await?;
    if a.detach {
        if ctx.json {
            print_json(&JobOut::new(&job, None));
        } else {
            println!("{}", job.id);
        }
        return Ok(exit::OK);
    }
    if !ctx.json {
        eprintln!("lb: job {} queued", job.id);
    }
    let mut off = 0u64;
    let mut cancelled = false;
    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    let mut state = "queued".to_string();
    loop {
        // The daemon answers as soon as there is output or the state changes.
        let chunk = tokio::select! {
            chunk = c.log_wait(&job.id, off, MAX_WAIT_MS, Some(&state)) => chunk?,
            _ = &mut ctrl_c, if !cancelled => {
                eprintln!("lb: cancelling job {} (Ctrl-C again to stop waiting)", job.id);
                c.cancel(&job.id).await?;
                cancelled = true;
                let id = job.id.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    eprintln!("lb: stopped waiting; job {id} may still be stopping");
                    std::process::exit(exit::CANCELLED);
                });
                continue;
            }
        };
        if let Some(new) = &chunk.state
            && *new != state
        {
            if !ctx.json
                && new == "running"
                && let Some(h) = &chunk.host
            {
                eprintln!("lb: job {} running on {h}", job.id);
            }
            state = new.clone();
        }
        if !chunk.data.is_empty() {
            emit(ctx.json, &chunk.data);
        }
        off = chunk.next_offset;
        if chunk.done {
            break;
        }
    }
    let job = c.wait(&job.id).await?;
    let mut code = job_exit_code(&job);
    let mut out_files = Vec::new();
    if !a.job.out.is_empty() {
        let dir = a.job.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
        match fetch_out(ctx, &c, &job, &dir).await {
            Ok(f) => out_files = f,
            Err(f) => {
                eprintln!("lb: {}", f.msg);
                if code == exit::OK {
                    code = f.code;
                }
            }
        }
    }
    if ctx.json {
        let output = tail(&read_all_log(&c, &job.id).await?);
        let mut out = JobOut::new(&job, Some(output));
        out.out_files = out_files;
        print_json(&out);
    } else {
        eprintln!("lb: {}", job_summary(&job));
    }
    Ok(code)
}

/// A job's state for tables: `reconnecting` is a running job whose host
/// the daemon is reconnecting to (`state` stays `running` in JSON).
fn state_label(j: &Job) -> &'static str {
    match (j.state, j.reconnecting_since) {
        (JobState::Running, Some(_)) => "reconnecting",
        (s, _) => s.as_str(),
    }
}

fn job_summary(j: &Job) -> String {
    let host = j.host.as_deref().unwrap_or("-");
    let mut s = format!("job {} on {host}: {}", j.id, j.state.as_str());
    if let (JobState::Running, Some(t)) = (j.state, j.reconnecting_since) {
        let secs = crate::api::now_ms().saturating_sub(t) as f64 / 1000.0;
        s += &format!(
            " (lost its connection to {host}; reconnecting for {}",
            fmt_secs(Some(secs))
        );
        if let Some(until) = j.reconnecting_until {
            s += &format!(
                ", gives up on it there in {} and runs the job again elsewhere",
                time_left(until)
            );
        }
        s += ")";
    }
    if let Some(c) = j.exit_code {
        s += &format!(" (exit {c}, {})", fmt_secs(j.duration_secs()));
    }
    if let Some(e) = &j.error {
        s += &format!(": {e}");
    }
    s
}

fn read_lines(path: &PathBuf) -> R<Vec<String>> {
    let text = if path.as_os_str() == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
            .map_err(|e| Fail::new(exit::FAILED, format!("cannot read stdin: {e}")))?;
        s
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Fail::new(exit::FAILED, format!("cannot read {}: {e}", path.display())))?
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

async fn batch(ctx: &Ctx, a: BatchArgs) -> R<i32> {
    let lines = read_lines(&a.file)?;
    if lines.is_empty() {
        return Err(Fail::new(exit::USAGE, "the batch file has no commands"));
    }
    let c = ctx.client()?;
    let mut specs: Vec<JobSpec> = lines.into_iter().map(|l| a.job.spec(l)).collect();
    send_here(ctx, &c, &a.job, &mut specs).await?;
    let out = out_dirs(&a.job, |i, _| format!("job-{i}"));
    submit_and_wait(ctx, &c, specs, a.quiet, |i, _| format!("{i}"), out).await
}

async fn shard(ctx: &Ctx, a: ShardArgs) -> R<i32> {
    let c = ctx.client()?;
    let n = match (a.shards, a.auto) {
        (Some(n), _) if n > 0 => n,
        (Some(_), _) => return Err(Fail::new(exit::USAGE, "-n must be at least 1")),
        (None, _) => {
            let probe = a.job.spec(String::new());
            let d = Demand::of(&probe, &[]);
            let cpus = d.cpus;
            let mem = d.mem_mb;
            let hosts = c.hosts().await?;
            let n: u32 = hosts
                .iter()
                .filter(|h| takes(h, &a.job.requires))
                .map(|h| {
                    let views: Vec<GpuView> = h.gpus.iter().map(gpu_view).collect();
                    let by_gpu = scheduler::gpu_jobs_fit(&views, &d);
                    let by_mem = mem_room(h).checked_div(mem).unwrap_or(u64::MAX);
                    (h.free / cpus)
                        .min(by_gpu)
                        .min(by_mem.min(u32::MAX as u64) as u32)
                })
                .sum();
            if n == 0 {
                return Err(Fail::new(
                    exit::NO_HOST,
                    "no room on matching hosts right now (free slots, and GPUs or memory if asked for).\nFix: pass -n N to queue N shards anyway, or check `lb hosts`.",
                ));
            }
            n
        }
    };
    let cmd = join_cmd(&a.cmd);
    let group = format!("shard-{}", crate::api::now_ms());
    let mut specs: Vec<JobSpec> = (0..n)
        .map(|i| {
            let mut s = a.job.spec(cmd.clone());
            s.shard = Some(i);
            s.shards = Some(n);
            s.group = Some(group.clone());
            s
        })
        .collect();
    if !ctx.json {
        eprintln!("lb: {n} shards");
    }
    send_here(ctx, &c, &a.job, &mut specs).await?;
    let out = out_dirs(&a.job, |i, _| format!("shard-{i}"));
    submit_and_wait(ctx, &c, specs, a.quiet, |i, _| format!("shard {i}"), out).await
}

/// RAM a `--mem` job can count on there now (what the scheduler checks).
fn mem_room(h: &HostInfo) -> u64 {
    h.mem_free_mb.unwrap_or(0).saturating_sub(h.mem_reserved_mb)
}

/// Would `host` take a job with these `requires` (tags and dedicated opt-in)?
/// A GPU as the scheduler sees it, from `lb hosts` data.
fn gpu_view(g: &GpuInfo) -> GpuView {
    let open = g.state == "free" || g.state == "shared";
    GpuView {
        vendor: g.vendor,
        mem_mb: g.mem_mb,
        free: g.state == "free",
        open,
        share_used: (g.share_used * scheduler::WHOLE_GPU as f64).round() as u32,
        mem_room_mb: g.mem_room_mb.unwrap_or(g.mem_mb),
    }
}

fn takes(h: &HostInfo, requires: &[String]) -> bool {
    requires.iter().all(|t| h.tags.contains(t))
        && (h.opt_in.is_empty() || requires.iter().any(|t| h.opt_in.contains(t)))
}

async fn each(ctx: &Ctx, a: EachArgs) -> R<i32> {
    let c = ctx.client()?;
    let hosts = c.hosts().await?;
    let targets: Vec<&HostInfo> = hosts
        .iter()
        .filter(|h| h.status == HostStatus::Online && h.enabled)
        .filter(|h| takes(h, &a.job.requires))
        .collect();
    if targets.is_empty() {
        return Err(Fail::new(
            exit::NO_HOST,
            "no online, enabled host matches.\nFix: check `lb hosts` (offline hosts are skipped; `lb enable HOST` undoes a drain).",
        ));
    }
    let skipped: Vec<&str> = hosts
        .iter()
        .filter(|h| !targets.iter().any(|t| t.name == h.name))
        .map(|h| h.name.as_str())
        .collect();
    if !ctx.json && !skipped.is_empty() {
        eprintln!(
            "lb: skipping {} (offline, drained, not matching or dedicated)",
            skipped.join(", ")
        );
    }
    let cmd = join_cmd(&a.cmd);
    let mut specs: Vec<JobSpec> = targets
        .iter()
        .map(|h| {
            let mut s = a.job.spec(cmd.clone());
            s.requires.push(h.name.clone());
            s
        })
        .collect();
    send_here(ctx, &c, &a.job, &mut specs).await?;
    let out = out_dirs(&a.job, |_, j| {
        j.spec.requires.last().cloned().unwrap_or_default()
    });
    submit_and_wait(
        ctx,
        &c,
        specs,
        a.quiet,
        |_, j| j.host.clone().unwrap_or_default(),
        out,
    )
    .await
}

#[derive(Serialize)]
struct Summary {
    ok: bool,
    total: usize,
    succeeded: usize,
    jobs: Vec<SummaryJob>,
}

#[derive(Serialize)]
struct SummaryJob {
    index: usize,
    id: String,
    host: Option<String>,
    state: JobState,
    exit_code: Option<i32>,
    duration_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shard: Option<u32>,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    output: String,
    /// `--out` files copied back, as local paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    out_files: Vec<String>,
}

/// Where each job of a batch/shard/each puts its `--out` files: its own
/// subdir of `--out-dir`, so jobs never overwrite each other's files.
type OutDirs = Option<Box<dyn Fn(usize, &Job) -> PathBuf>>;

fn out_dirs(opts: &JobOpts, sub: impl Fn(usize, &Job) -> String + 'static) -> OutDirs {
    if opts.out.is_empty() {
        return None;
    }
    let base = opts.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
    Some(Box::new(move |i, j| base.join(sub(i, j))))
}

/// Submit jobs, stream their output with a `[label@host]` prefix, wait for all
/// of them and print a summary.
async fn submit_and_wait(
    ctx: &Ctx,
    c: &Client,
    specs: Vec<JobSpec>,
    quiet: bool,
    label: impl Fn(usize, &Job) -> String,
    out_dir: OutDirs,
) -> R<i32> {
    // One request: either every job is queued or none is.
    let mut jobs: Vec<Job> = c.submit_many(&specs).await?;
    let n = jobs.len();
    let index: HashMap<String, usize> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| (j.id.clone(), i))
        .collect();
    let mut offsets = vec![0u64; n];
    let mut partial: Vec<Vec<u8>> = vec![Vec::new(); n];
    let mut outputs: Vec<Vec<u8>> = vec![Vec::new(); n];
    let mut done = vec![false; n];
    let mut out_files: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut out_failed = false;
    let mut cancelled = false;
    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    while done.iter().any(|d| !d) {
        let pending: Vec<WatchItem> = (0..n)
            .filter(|i| !done[*i])
            .map(|i| WatchItem {
                id: jobs[i].id.clone(),
                offset: offsets[i],
            })
            .collect();
        // The daemon answers as soon as any of them has output or finishes.
        let news = tokio::select! {
            news = c.watch(pending, MAX_WAIT_MS) => news?,
            _ = &mut ctrl_c, if !cancelled => {
                eprintln!("lb: cancelling {n} jobs");
                for j in &jobs {
                    let _ = c.cancel(&j.id).await;
                }
                cancelled = true;
                continue;
            }
        };
        let mut to_fetch: Vec<(usize, PathBuf)> = Vec::new();
        for u in news.updates {
            let Some(&i) = index.get(&u.id) else {
                continue;
            };
            let data = B64.decode(u.data.as_bytes()).unwrap_or_default();
            offsets[i] = u.next_offset;
            jobs[i] = u.job;
            if !data.is_empty() {
                outputs[i].extend_from_slice(&data);
                if outputs[i].len() > 2 * OUTPUT_TAIL {
                    let cut = outputs[i].len() - OUTPUT_TAIL;
                    outputs[i].drain(..cut);
                }
                if !quiet {
                    partial[i].extend_from_slice(&data);
                    let prefix = line_prefix(&label(i, &jobs[i]), jobs[i].host.as_deref());
                    emit_lines(ctx.json, &prefix, &mut partial[i], false);
                }
            }
            if u.done {
                done[i] = true;
                if !quiet {
                    let prefix = line_prefix(&label(i, &jobs[i]), jobs[i].host.as_deref());
                    emit_lines(ctx.json, &prefix, &mut partial[i], true);
                }
                if let Some(dir) = &out_dir {
                    to_fetch.push((i, dir(i, &jobs[i])));
                }
            }
        }
        if to_fetch.len() == 1 {
            let (i, dir) = to_fetch.pop().unwrap();
            match fetch_out(ctx, c, &jobs[i], &dir).await {
                Ok(f) => out_files[i] = f,
                Err(f) => {
                    eprintln!("lb: {}", f.msg);
                    out_failed = true;
                }
            }
        } else if to_fetch.len() > 1 {
            let mut set = tokio::task::JoinSet::new();
            let json = ctx.json;
            for (i, dir) in to_fetch {
                let c = c.clone();
                let job = jobs[i].clone();
                set.spawn(async move {
                    let tmp_ctx = Ctx {
                        json,
                        config_path: PathBuf::new(),
                        url: None,
                        token: None,
                    };
                    (i, fetch_out(&tmp_ctx, &c, &job, &dir).await)
                });
            }
            while let Some(res) = set.join_next().await {
                match res {
                    Ok((i, Ok(f))) => out_files[i] = f,
                    Ok((_, Err(f))) => {
                        eprintln!("lb: {}", f.msg);
                        out_failed = true;
                    }
                    Err(e) => {
                        eprintln!("lb: fetching --out failed: {e}");
                        out_failed = true;
                    }
                }
            }
        }
    }
    let succeeded = jobs
        .iter()
        .filter(|j| j.state == JobState::Succeeded)
        .count();
    let ok = succeeded == n && !out_failed;
    if ctx.json {
        let summary = Summary {
            ok,
            total: n,
            succeeded,
            jobs: jobs
                .iter()
                .enumerate()
                .map(|(i, j)| SummaryJob {
                    index: i,
                    id: j.id.clone(),
                    host: j.host.clone(),
                    state: j.state,
                    exit_code: j.exit_code,
                    duration_secs: j.duration_secs(),
                    shard: j.spec.shard,
                    command: j.spec.command.clone(),
                    error: j.error.clone(),
                    output: tail(&outputs[i]),
                    out_files: std::mem::take(&mut out_files[i]),
                })
                .collect(),
        };
        print_json(&summary);
    } else {
        let mut rows = Vec::new();
        for (i, j) in jobs.iter().enumerate() {
            rows.push(vec![
                label(i, j),
                j.id.clone(),
                j.host.clone().unwrap_or("-".into()),
                j.state.as_str().into(),
                j.exit_code.map(|c| c.to_string()).unwrap_or("-".into()),
                fmt_secs(j.duration_secs()),
                truncate(&j.spec.command, 60),
            ]);
        }
        eprintln!();
        print_table(
            &["#", "JOB", "HOST", "STATE", "EXIT", "TIME", "COMMAND"],
            rows,
        );
        let mut per_host: BTreeMap<String, usize> = BTreeMap::new();
        for j in &jobs {
            *per_host
                .entry(j.host.clone().unwrap_or("-".into()))
                .or_default() += 1;
        }
        let spread: Vec<String> = per_host.iter().map(|(h, n)| format!("{h}={n}")).collect();
        println!("{succeeded}/{n} succeeded; per host: {}", spread.join(" "));
    }
    Ok(if ok { exit::OK } else { exit::FAILED })
}

/// `[shard 3@pc] ` or just `[pc] ` when the label is the host.
fn line_prefix(label: &str, host: Option<&str>) -> String {
    match host {
        Some(h) if h == label => format!("[{h}] "),
        Some(h) => format!("[{label}@{h}] "),
        None => format!("[{label}] "),
    }
}

fn emit_lines(json: bool, prefix: &str, buf: &mut Vec<u8>, flush_all: bool) {
    let p = prefix.as_bytes();
    let mut out = Vec::with_capacity(buf.len() + p.len() * 8);
    let mut start = 0;
    while let Some(rel) = buf[start..].iter().position(|b| *b == b'\n') {
        let end = start + rel + 1;
        out.extend_from_slice(p);
        out.extend_from_slice(&buf[start..end]);
        start = end;
    }
    if start > 0 {
        buf.drain(..start);
    }
    if flush_all && !buf.is_empty() {
        out.extend_from_slice(p);
        out.extend_from_slice(buf);
        buf.clear();
        out.push(b'\n');
    }
    if !out.is_empty() {
        emit(json, &out);
    }
}

fn truncate(s: &str, n: usize) -> String {
    let one_line = s.replace('\n', " ");
    if one_line.chars().count() <= n {
        one_line
    } else {
        one_line.chars().take(n - 1).collect::<String>() + "…"
    }
}

fn print_table(header: &[&str], mut rows: Vec<Vec<String>>) {
    rows.insert(0, header.iter().map(|h| h.to_string()).collect());
    let widths: Vec<usize> = (0..header.len())
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    for r in &rows {
        let mut line = String::new();
        for (c, cell) in r.iter().enumerate() {
            if c + 1 == r.len() {
                line += cell;
            } else {
                line += &format!("{cell:<w$}  ", w = widths[c]);
            }
        }
        println!("{}", line.trim_end());
    }
}

async fn status(ctx: &Ctx, a: StatusArgs) -> R<i32> {
    let c = ctx.client()?;
    if let Some(id) = a.id {
        let j = c.job(&id).await?;
        if ctx.json {
            print_json(&JobOut::new(&j, None));
        } else {
            println!("{}", job_summary(&j));
            println!("command: {}", j.spec.command);
            println!("attempts: {} ({})", j.attempts, j.hosts_tried.join(", "));
            if j.restart_reruns > 0 {
                println!(
                    "restart reruns: {} (ran again after a daemon restart found it gone; not counted against --retries)",
                    j.restart_reruns
                );
            }
            if j.spec.priority() != Priority::Normal {
                println!("priority: {}", j.spec.priority().as_str());
            }
            if let Some(r) = &j.spec.repo {
                println!("repo: {r} @ {}", j.spec.rev.as_deref().unwrap_or("HEAD"));
            }
            if !j.spec.secrets.is_empty() {
                let names: Vec<String> = j
                    .spec
                    .secrets
                    .0
                    .keys()
                    .map(|k| format!("{k}={SECRET_MASK}"))
                    .collect();
                println!("secrets: {}", names.join(" "));
            }
        }
        return Ok(exit::OK);
    }
    let mut jobs = if a.all {
        c.jobs().await?
    } else {
        c.last_jobs(30).await?
    };
    if !a.all && jobs.len() > 30 {
        jobs.drain(..jobs.len() - 30);
    }
    if ctx.json {
        let out: Vec<JobOut> = jobs.iter().map(|j| JobOut::new(j, None)).collect();
        print_json(&out);
        return Ok(exit::OK);
    }
    if jobs.is_empty() {
        println!("no jobs yet; try `lb run -- 'uname -a'`");
        return Ok(exit::OK);
    }
    let now = crate::api::now_ms();
    // The priority column only shows up when some job isn't normal.
    let prio = jobs.iter().any(|j| j.spec.priority() != Priority::Normal);
    let mut rows = Vec::new();
    for j in &jobs {
        let mut row = vec![
            j.id.clone(),
            state_label(j).into(),
            j.host.clone().unwrap_or("-".into()),
            j.exit_code.map(|c| c.to_string()).unwrap_or("-".into()),
            fmt_secs(j.duration_secs()),
            fmt_secs(Some(now.saturating_sub(j.submitted_at) as f64 / 1000.0)),
            truncate(j.spec.name.as_deref().unwrap_or(&j.spec.command), 60),
        ];
        if prio {
            row.insert(
                2,
                match j.spec.priority() {
                    Priority::Normal => "-".into(),
                    p => p.as_str().into(),
                },
            );
        }
        rows.push(row);
    }
    let mut header = vec![
        "JOB",
        "STATE",
        "HOST",
        "EXIT",
        "TIME",
        "AGE",
        "NAME/COMMAND",
    ];
    if prio {
        header.insert(2, "PRIO");
    }
    print_table(&header, rows);
    for j in &jobs {
        if let (JobState::Running, Some(_), Some(until)) =
            (j.state, j.reconnecting_since, j.reconnecting_until)
        {
            println!(
                "{}: {} can't be reached; lb waits {} more for it, then runs the job again elsewhere (`lb cancel {}` gives up on it now)",
                j.id,
                j.host.as_deref().unwrap_or("its host"),
                time_left(until),
                j.id
            );
        }
    }
    Ok(exit::OK)
}

/// Time from now until `until` (unix ms): `23m05s`, `0.0s` once it passed.
fn time_left(until: u64) -> String {
    let left = until.saturating_sub(crate::api::now_ms());
    fmt_secs(Some((left / 1000) as f64))
}

async fn hosts(ctx: &Ctx) -> R<i32> {
    let c = ctx.client()?;
    let (hs, health) = if ctx.json {
        (c.hosts().await?, None)
    } else {
        let (hs, h) = tokio::join!(c.hosts(), c.health());
        (hs?, h.ok())
    };
    if ctx.json {
        print_json(&hs);
        return Ok(exit::OK);
    }
    let mut rows = Vec::new();
    for h in &hs {
        let mut note = Vec::new();
        if !h.enabled {
            note.push("drained".to_string());
        }
        if h.suspect {
            note.push("suspect".to_string());
        }
        if h.session_mode.as_deref() == Some("per-job") {
            note.push("new ssh session per job (shell can't stay open)".to_string());
        }
        if h.disk_low {
            note.push(format!(
                "low disk ({} free, under min_free_disk_mb): no new jobs",
                gb(h.disk_free_mb)
            ));
        }
        if !h.waiting_jobs.is_empty() {
            let n = h.waiting_jobs.len();
            let mut s = format!(
                "{n} running job{} can't reach it",
                if n == 1 { "" } else { "s" }
            );
            if let Some(until) = h.waiting_jobs.iter().filter_map(|w| w.until).min() {
                s += &format!(" (the first runs elsewhere in {})", time_left(until));
            }
            note.push(s);
        }
        if !h.left_behind.is_empty() {
            note.push(format!(
                "old attempt of {} killed once it answers",
                h.left_behind.join(", ")
            ));
        }
        if h.gpus.iter().any(|g| g.state == "busy") {
            note.push("GPU busy with other work".to_string());
        }
        for g in h.gpus.iter().filter(|g| g.state == "shared") {
            let mut n = format!(
                "GPU {} shared by {} job{} ({:.0}% held",
                g.index,
                g.shared_jobs,
                if g.shared_jobs == 1 { "" } else { "s" },
                g.share_used * 100.0
            );
            if let Some(room) = g.mem_room_mb {
                n.push_str(&format!(", {} free", gb(Some(room))));
            }
            n.push(')');
            note.push(n);
        }
        if h.overloaded {
            note.push(overload_note(h));
        }
        if h.external > 0 {
            let s = if h.external == 1 { "" } else { "s" };
            note.push(format!("{} core{s} busy with other work", h.external));
        }
        if h.colab && h.status != HostStatus::Online {
            note.push("no Colab runtime connected (run the lb notebook in Colab)".into());
        } else if let Some(e) = &h.last_error {
            note.push(truncate(e, 70));
        }
        if !h.opt_in.is_empty() {
            note.push(format!("only for --requires {}", h.opt_in.join("|")));
        }
        if h.fallback && hs.iter().any(|o| !o.fallback) {
            note.push("used after the other hosts".into());
        }
        rows.push(vec![
            h.name.clone(),
            h.status.as_str().into(),
            h.os.clone(),
            h.cores.map(|c| c.to_string()).unwrap_or("-".into()),
            match h.slots {
                Some(s) if h.reserve > 0 => format!("{}(-{})", s, h.reserve),
                Some(s) => s.to_string(),
                None => "-".into(),
            },
            h.used.to_string(),
            h.free.to_string(),
            h.busy.map(|b| format!("{b:.1}")).unwrap_or("-".into()),
            mem_cell(h),
            gb(h.disk_free_mb),
            gpu_cell(h),
            if h.tools.is_empty() {
                "-".into()
            } else {
                h.tools.join(",")
            },
            note.join("; "),
        ]);
    }
    let header = "HOST STATUS OS CORES SLOTS USED FREE BUSY MEM_FREE DISK_FREE GPU TOOLS NOTE";
    print_table(&header.split(' ').collect::<Vec<_>>(), rows);
    if let Some(h) = health
        && let (Some(dir), Some(free)) = (h["state_dir"].as_str(), h["state_dir_free_mb"].as_u64())
    {
        println!("daemon state dir {dir}: {} free", gb(Some(free)));
    }
    Ok(exit::OK)
}

/// `overloaded: load 17 on 8 cores, 94% CPU pressure`.
fn overload_note(h: &HostInfo) -> String {
    let mut s = format!(
        "overloaded: load {} on {} cores",
        fmt_load(h.load1.unwrap_or(0.0)),
        h.cores.unwrap_or(0)
    );
    if let Some(p) = h.cpu_pressure {
        s.push_str(&format!(", {p:.0}% CPU pressure"));
    }
    s
}

/// A load average without needless decimals: `17`, `8.5`.
fn fmt_load(l: f64) -> String {
    if l >= 10.0 {
        format!("{l:.0}")
    } else {
        format!("{l:.1}")
    }
}

/// MB as `12.3G`, or `-`.
fn gb(mb: Option<u64>) -> String {
    mb.map(|m| format!("{:.1}G", m as f64 / 1024.0))
        .unwrap_or("-".into())
}

/// `5.5G/16G`: free for `--mem` jobs now, then physical RAM.
fn mem_cell(h: &HostInfo) -> String {
    match (h.mem_free_mb, h.mem_total_mb) {
        (None, _) => "-".into(),
        (Some(_), None) => gb(Some(mem_room(h))),
        (Some(_), Some(t)) => format!("{}/{}G", gb(Some(mem_room(h))), (t as f64 / 1024.0).round()),
    }
}

/// `1/1 nvidia RTX 2070 SUPER 8G`: free/total, the vendor, then the model
/// (`nvidia mixed` for different models, `mixed` for different vendors).
fn gpu_cell(h: &HostInfo) -> String {
    let Some(g) = h.gpus.first() else {
        return "-".into();
    };
    let name = g
        .name
        .trim_start_matches("NVIDIA ")
        .trim_start_matches("GeForce ")
        .trim_start_matches("AMD ");
    let mem = (g.mem_mb as f64 / 1024.0).round();
    let vendor = match g.vendor {
        GpuVendor::Unknown => String::new(),
        v => format!("{} ", v.as_str()),
    };
    let model = if h
        .gpus
        .iter()
        .all(|x| x.name == g.name && x.vendor == g.vendor)
    {
        format!("{vendor}{name} {mem}G")
    } else if h.gpus.iter().all(|x| x.vendor == g.vendor) {
        format!("{vendor}mixed")
    } else {
        "mixed".into()
    };
    format!("{}/{} {model}", h.gpus_free, h.gpus.len())
}

async fn logs(ctx: &Ctx, a: LogsArgs) -> R<i32> {
    let c = ctx.client()?;
    if ctx.json {
        let mut j = c.job(&a.id).await?;
        if a.follow {
            j = c.wait(&a.id).await?;
        }
        let out = read_all_log(&c, &a.id).await?;
        print_json(&serde_json::json!({
            "id": j.id, "state": j.state, "output": tail(&out)
        }));
        return Ok(exit::OK);
    }
    let mut off = 0;
    loop {
        // Following: the daemon holds the request until there is more.
        let wait = if a.follow { MAX_WAIT_MS } else { 0 };
        let chunk = c.log_wait(&a.id, off, wait, None).await?;
        emit(false, &chunk.data);
        off = chunk.next_offset;
        if chunk.done || (!a.follow && chunk.data.is_empty()) {
            break;
        }
    }
    if a.follow {
        let j = c.job(&a.id).await?;
        eprintln!("lb: {}", job_summary(&j));
    }
    Ok(exit::OK)
}

async fn cancel(ctx: &Ctx, ids: Vec<String>) -> R<i32> {
    let c = ctx.client()?;
    let mut out = Vec::new();
    for id in &ids {
        let j = c.cancel(id).await?;
        if !ctx.json {
            match j.state {
                JobState::Running => println!(
                    "{id}: cancel requested (was running on {})",
                    j.host.as_deref().unwrap_or("?")
                ),
                s => println!("{id}: {}", s.as_str()),
            }
        }
        out.push(j);
    }
    if ctx.json {
        if out.len() == 1 {
            print_json(&out[0]);
        } else {
            print_json(&out);
        }
    }
    Ok(exit::OK)
}

async fn set_host(ctx: &Ctx, name: &str, enabled: bool) -> R<i32> {
    let c = ctx.client()?;
    let h = c.set_host(name, enabled).await?;
    if ctx.json {
        print_json(&h);
    } else if enabled {
        println!("{name}: enabled");
    } else {
        println!("{name}: drained (running jobs finish; `lb enable {name}` to undo)");
    }
    Ok(exit::OK)
}

/// All visible subcommand names, for docs tests (hidden ones like `lb man` are
/// documented in docs/REFERENCE.md instead).
pub fn subcommand_names() -> Vec<String> {
    Cli::command()
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .map(|s| s.get_name().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_cell_names_vendor_and_model() {
        let host = |gpus: serde_json::Value| -> HostInfo {
            serde_json::from_value(serde_json::json!({
                "name": "pc", "ssh": null, "os": "linux", "status": "online",
                "enabled": true, "suspect": false, "cores": 8, "slots": null,
                "reserve": 0, "used": 0, "running_jobs": 0, "external": 0, "free": 8,
                "busy": 0.0, "mem_free_mb": null, "load1": null, "uname": null,
                "tags": [], "last_error": null, "last_probe_secs_ago": 3,
                "gpus": gpus, "gpus_free": 1,
            }))
            .unwrap()
        };
        let g = |vendor: &str, name: &str| {
            serde_json::json!({"index": 0, "vendor": vendor, "name": name,
                "mem_mb": 8192, "mem_used_mb": 0, "util": 0, "state": "free"})
        };
        let nv = g("nvidia", "NVIDIA GeForce RTX 2070 SUPER");
        assert_eq!(
            gpu_cell(&host(serde_json::json!([nv]))),
            "1/1 nvidia RTX 2070 SUPER 8G"
        );
        let amd = g("amd", "AMD Radeon RX 7900 XTX");
        assert_eq!(
            gpu_cell(&host(serde_json::json!([amd]))),
            "1/1 amd Radeon RX 7900 XTX 8G"
        );
        let amd2 = g("amd", "AMD Instinct MI210");
        assert_eq!(
            gpu_cell(&host(serde_json::json!([amd, amd2]))),
            "1/2 amd mixed"
        );
        assert_eq!(gpu_cell(&host(serde_json::json!([nv, amd]))), "1/2 mixed");
        assert_eq!(
            gpu_cell(&host(serde_json::json!([g("unknown", "GPU")]))),
            "1/1 GPU 8G"
        );
        // From a daemon that predates vendors.
        let mut old = nv.clone();
        old.as_object_mut().unwrap().remove("vendor");
        assert_eq!(
            gpu_cell(&host(serde_json::json!([old]))),
            "1/1 nvidia RTX 2070 SUPER 8G"
        );
        assert_eq!(gpu_cell(&host(serde_json::json!([]))), "-");
    }

    #[test]
    fn overload_note_says_why() {
        let mut h: HostInfo = serde_json::from_value(serde_json::json!({
            "name": "contabo", "ssh": null, "os": "linux", "status": "online",
            "enabled": true, "suspect": false, "cores": 8, "slots": null,
            "reserve": 3, "used": 6, "running_jobs": 1, "external": 1, "free": 0,
            "busy": 8.0, "mem_free_mb": null, "load1": 17.04, "uname": null,
            "tags": [], "last_error": null, "last_probe_secs_ago": 3,
            "overloaded": true, "cpu_pressure": 93.6,
        }))
        .unwrap();
        assert_eq!(
            overload_note(&h),
            "overloaded: load 17 on 8 cores, 94% CPU pressure"
        );
        h.load1 = Some(8.53);
        h.cpu_pressure = None;
        assert_eq!(overload_note(&h), "overloaded: load 8.5 on 8 cores");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Ok(90));
        assert_eq!(parse_duration("10m"), Ok(600));
        assert_eq!(parse_duration("2h"), Ok(7200));
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("0").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M"), Ok(512));
        assert_eq!(parse_size("4G"), Ok(4096));
        assert_eq!(parse_size("4gb"), Ok(4096));
        assert_eq!(parse_size(" 4GiB "), Ok(4096));
        assert_eq!(parse_size("1.5G"), Ok(1536));
        assert_eq!(parse_size("2T"), Ok(2 * 1024 * 1024));
        assert_eq!(parse_size("100K"), Ok(1), "rounds up to whole MiB");
        for bad in ["4", "G", "0G", "-1G", "4X", "", "nanG"] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn mem_flags_build_spec() {
        let args = "lb run --gpus 1 --mem 4G --gpu-mem 10G -- x";
        let c = Cli::try_parse_from(args.split(' ')).unwrap();
        let Cmd::Run(a) = c.cmd else { panic!() };
        let s = a.job.spec("x".into());
        assert_eq!((s.mem_mb, s.gpu_mem_mb), (Some(4096), Some(10240)));
        // Shares, and --gpu-mem alone, ask to share a GPU.
        let spec = |args: &str| {
            let c = Cli::try_parse_from(format!("lb run {args} -- x").split(' ')).unwrap();
            let Cmd::Run(a) = c.cmd else { panic!() };
            a.job.spec("x".into())
        };
        let s = spec("--gpus 0.25");
        assert_eq!((s.gpus(), s.gpu_share_milli()), (0, Some(250)));
        let s = spec("--gpu-mem 3G");
        assert_eq!(
            (s.gpus(), s.gpu_share_milli(), s.gpu_mem_mb),
            (0, Some(0), Some(3072))
        );
        let s = spec("--gpus 2 --gpu-mem 3G");
        assert_eq!((s.gpus(), s.gpu_share_milli()), (2, None));
        assert_eq!(spec("--gpus 0").gpu_share_milli(), None);
        for bad in ["1.5", "-1", "x", "0.0001", "NaN", "inf"] {
            let args = format!("lb run --gpus {bad} -- x");
            assert!(Cli::try_parse_from(args.split(' ')).is_err(), "{bad}");
        }
        for cmd in ["batch f", "shard -n 2 -- x", "each -- x"] {
            let args = format!("lb {cmd}");
            let mut v: Vec<&str> = args.split(' ').collect();
            v.insert(2, "--mem");
            v.insert(3, "1G");
            assert!(Cli::try_parse_from(&v).is_ok(), "{v:?}");
        }
    }

    #[test]
    fn completions_generate_for_every_shell() {
        use clap::ValueEnum;
        for &shell in clap_complete::Shell::value_variants() {
            let mut out = Vec::new();
            completions(shell, &mut out);
            let script = String::from_utf8(out).unwrap();
            assert!(script.contains("setup-agents"), "{shell}: {script}");
        }
    }

    #[test]
    fn man_page_renders() {
        let mut out = Vec::new();
        man_page(&mut out).unwrap();
        let page = String::from_utf8(out).unwrap();
        assert!(page.contains(".TH lb 1"), "{page}");
        assert!(page.contains("setup\\-agents"), "{page}");
        assert!(!subcommand_names().contains(&"man".to_string()));

        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("man1");
        man_pages_to(&sub).unwrap();
        for page in ["lb.1", "lb-run.1", "lb-colab-setup.1", "lb-completions.1"] {
            assert!(sub.join(page).is_file(), "{page} missing");
        }
        assert!(!sub.join("lb-man.1").exists(), "hidden command got a page");
    }

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn run_accepts_command_with_or_without_dashes() {
        let c =
            Cli::try_parse_from(["lb", "run", "--cpus", "2", "--", "echo", "-n", "hi"]).unwrap();
        let Cmd::Run(a) = c.cmd else { panic!() };
        assert_eq!(join_cmd(&a.cmd), "echo -n hi");
        assert_eq!(a.job.cpus, Some(2));
        let c = Cli::try_parse_from(["lb", "--json", "run", "uname -a"]).unwrap();
        assert!(c.json);
        let Cmd::Run(a) = c.cmd else { panic!() };
        assert_eq!(join_cmd(&a.cmd), "uname -a");
    }

    #[test]
    fn job_flags_build_spec() {
        let args = "lb shard -n 4 --requires linux,cargo --env A=1=2 --timeout 1m -- x";
        let c = Cli::try_parse_from(args.split(' ')).unwrap();
        let Cmd::Shard(a) = c.cmd else { panic!() };
        let s = a.job.spec("x".into());
        assert_eq!(s.priority(), Priority::Normal, "shards default to normal");
        assert_eq!(s.requires, vec!["linux", "cargo"]);
        for (cmd, want) in [("run", Priority::High), ("batch", Priority::Low)] {
            let c = Cli::try_parse_from(["lb", cmd, "--priority", want.as_str(), "x"]).unwrap();
            let opts = match c.cmd {
                Cmd::Run(a) => a.job,
                Cmd::Batch(a) => a.job,
                _ => panic!(),
            };
            assert_eq!(opts.spec("x".into()).priority, Some(want));
        }
        assert!(Cli::try_parse_from(["lb", "run", "--priority", "urgent", "x"]).is_err());
        assert_eq!(s.env.get("A").map(String::as_str), Some("1=2"));
        assert_eq!(s.timeout_secs, Some(60));
        // SAFETY: tests in this module don't read this variable elsewhere.
        unsafe { std::env::set_var("LB_TEST_SECRET_FROM_ENV", "from-env") };
        let args = "lb run --secret A=x=y --secret LB_TEST_SECRET_FROM_ENV -- x";
        let c = Cli::try_parse_from(args.split(' ')).unwrap();
        let Cmd::Run(a) = c.cmd else { panic!() };
        assert!(!format!("{a:?}").contains("x=y"));
        let s = a.job.spec("x".into());
        assert_eq!(s.secrets.0["A"], "x=y");
        assert_eq!(s.secrets.0["LB_TEST_SECRET_FROM_ENV"], "from-env");
        assert!(s.env.is_empty());
        let e = Cli::try_parse_from(["lb", "run", "--secret", "LB_TEST_UNSET_9", "x"]).unwrap_err();
        assert!(e.to_string().contains("not set"), "{e}");
        assert!(
            Cli::try_parse_from(["lb", "shard", "--", "x"]).is_err(),
            "-n or --auto"
        );
    }

    #[test]
    fn exit_codes_for_states() {
        let mut j: Job = serde_json::from_value(serde_json::json!({
            "id": "x", "spec": {"command": "c"}, "state": "failed", "host": null,
            "attempts": 1, "exit_code": 3, "error": null, "submitted_at": 0,
            "started_at": null, "finished_at": null
        }))
        .unwrap();
        assert_eq!(job_exit_code(&j), 3);
        j.state = JobState::TimedOut;
        assert_eq!(job_exit_code(&j), exit::TIMED_OUT);
        j.state = JobState::Cancelled;
        assert_eq!(job_exit_code(&j), exit::CANCELLED);
        j.state = JobState::Error;
        j.error_kind = Some("no_eligible_host".into());
        assert_eq!(job_exit_code(&j), exit::NO_HOST);
        j.error_kind = Some("transport".into());
        assert_eq!(job_exit_code(&j), exit::LOST);
    }

    #[test]
    fn every_subcommand_has_examples() {
        for sc in Cli::command().get_subcommands() {
            let help = sc
                .get_after_help()
                .map(|h| h.to_string())
                .unwrap_or_default();
            assert!(
                help.contains("Examples:"),
                "{} has no examples",
                sc.get_name()
            );
            assert!(
                help.contains("lb "),
                "{} examples don't use lb",
                sc.get_name()
            );
        }
        let top = Cli::command()
            .get_after_help()
            .map(|h| h.to_string())
            .unwrap_or_default();
        assert!(top.contains("lb guide"));
    }
}
