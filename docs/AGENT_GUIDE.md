# lb (loadbearer) cheat sheet

`lb` runs shell commands over SSH on whichever of your machines has free CPU, split by capacity; a daemon on this box schedules, you only use the CLI.

## Recipes
```sh
lb run -- 'cargo test --release'                   # 1. CI step: streams output, exits with the job's code
lb run --repo https://github.com/me/app.git --rev main --requires linux -- 'make test'
lb batch jobs.txt                                  # 2. fan out: one command per line, summary at the end
lb shard --auto -- './sim --part $LB_SHARD --of $LB_SHARDS'   # 3. simulation over all free slots
lb shard -n 40 --timeout 2h -- 'python sim.py --seed $LB_SHARD'
lb hosts                                           # 4. machines, status, free slots
lb each -- 'uname -a'                              #    once on every online machine
lb status                                          # 5. recent jobs
lb logs 1a2b3c4d -f                                #    read or follow a job's output
lb cancel 1a2b3c4d                                 #    kill it (whole process tree, also on Windows)
```

## Job flags (run, batch, shard, each)
- `--requires TAG` (repeatable): host must have the tag; OS (`linux`/`windows`) and host names (`contabo`, `pc`, `laptop`) are tags.
- `--cpus N` slots per job (default 1) · `--timeout 30m` kill after running this long · `--queue-timeout 10m` give up if no host takes it.
- `--repo URL --rev REV` check out code into the job dir first · `--env K=V` (repeatable) · `--name NAME` · `--retries N`.
- `run --detach` prints the job id and returns at once · `batch/shard/each -q` hides the streamed output.
- Global: `--json` machine-readable output · `--url`/`LB_URL` and `--token`/`LB_TOKEN` to reach another daemon.
- Env inside every job: `LB_JOB_ID`, `LB_HOST`, `LB_SHARD`, `LB_SHARDS`.
- Other commands: `lb guide` (this sheet), `lb drain HOST`, `lb enable HOST`, `lb doctor`, `lb setup-agents`, `lb serve` (the daemon itself).

## Exit codes
- `lb run`: the job's own exit code (0 = success). `batch`/`shard`/`each`: 0 if every job succeeded, else 1.
- 2 bad usage · 69 daemon unreachable · 76 no eligible host · 78 config error
- 124 job timed out · 125 job setup failed (git clone/checkout) · 130 job cancelled · 255 host connection lost on every retry

## JSON (`--json`, on stdout; streamed job output goes to stderr)
- `run`, `status ID`, `cancel`: a job: `{"id","state","host","exit_code","attempts","error","duration_secs","output","spec":{"command",...}}`
- `batch`/`shard`/`each`: `{"ok":bool,"total":n,"succeeded":n,"jobs":[{"index","id","host","state","exit_code","duration_secs","command","output"}]}`
- `status`: `[job, ...]` (no output) · `hosts`: `[{"name","status","os","cores","slots","free","used","external","busy","tags","last_error","session_mode"}]`
- `logs ID`: `{"id","state","output"}` · `doctor`: `{"ok":bool,"checks":[{"name","ok","detail","fix"}]}`
- `state` is one of queued, running, succeeded, failed, cancelled, timed_out, error. `output` keeps the last 64 KB.

## Gotchas
- Single-quote the command (`lb run -- 'echo $LB_HOST'`) or your local shell expands it first.
- Jobs run in bash (Git Bash on Windows) in a fresh temp dir that is deleted afterwards: print results or push them somewhere. Background processes a job leaves behind are killed when its command exits.
- No stdin and no local files: use `--repo/--rev`. Private repos need git credentials on each host.
- Windows hosts have no cargo/Rust: add `--requires linux` for Rust builds.
- The laptop may be asleep or offline; jobs then go elsewhere or wait in the queue (`--queue-timeout`).
- Never interactive. If something fails, run `lb doctor` for exact fixes.
