# Security model

loadbearer runs shell commands on your machines. That is the whole point, so the one rule to keep in mind is:

**Anyone who can talk to the daemon can run any command, as you, on every machine in your config.**

Everything below is about who can talk to it, what runs where, and what lb leaves on disk.

## Checklist

- Keep `listen` on `127.0.0.1` (the default).
- If other people have accounts on the daemon's machine, set a `token`, even on loopback (see [Who can run jobs](#who-can-run-jobs)).
- Keep the config file private: `chmod 600 ~/.config/loadbearer/config.toml`. It holds the token.
- To use lb from another machine, reach the daemon through `ssh -L` or Tailscale. Don't open its port to a network.
- Pass passwords and API keys with `--secret`, not `--env`.
- Before `--here`, make sure `.env` files and keys are in `.gitignore` (see [What `--here` sends](#what---here-sends)).
- With Colab, treat the `lb colab secret` value like a private ssh key.

## Who can run jobs

The daemon (`lb serve`) serves an HTTP JSON API on `listen`, `127.0.0.1:7878` by default. It is plain HTTP, without TLS.

**Without a token** (the default), any program on the daemon's machine that can connect to that port can submit jobs. That includes programs run by **other user accounts** on the same machine: loopback is shared by every user. On your own computer or a server only you log in to, that is just you. On a machine you share, set a token.

**With a token**, every request except `GET /health` must send `Authorization: Bearer <token>`, or it gets 401. The daemon compares the token in constant time. `/health` stays open and shows only the version, the daemon's pid and start time, the number of hosts, the `state_dir` path and its free space. The CLI takes the token from `--token`, then `LB_TOKEN`, then the config's `token`, so on the daemon's machine `lb` finds it without help. To make one:

```sh
openssl rand -hex 32     # paste into the config as token = "..."
```

**Listening on another address**: if `listen` is not a loopback address (`0.0.0.0`, a LAN or Tailscale IP), `token` is required. The config is refused when it is loaded (`lb serve` exits with a config error) and again when the daemon starts, so an open, tokenless API on a network can't happen by mistake. The token still travels in clear text over plain HTTP, so prefer one of these to binding to a network address:

```sh
ssh -N -L 7878:127.0.0.1:7878 daemon-box     # then, on this machine: lb --url http://127.0.0.1:7878 hosts
```

or a Tailscale address (its traffic is encrypted) together with a token.

**Web pages** in a browser on the daemon's machine can't submit jobs:

- A page on another site can't send JSON to the API: the browser asks first (a CORS preflight), and the daemon never says yes.
- A page could try DNS rebinding: pointing its own domain name at `127.0.0.1` so the browser treats the API as the same site. Without a token, the daemon only answers requests addressed to an IP address or `localhost`; anything else gets 403 `bad_host`. With a token, the page doesn't have it.

If you put a reverse proxy in front of the daemon (nginx, `tailscale serve`), it passes its own host name, so a tokenless daemon refuses it: set a token.

## What runs where

- **The daemon's machine** runs `lb serve` as your user (a systemd user unit). It reaches every host with the system `ssh`, so your `~/.ssh/config`, keys and `known_hosts` apply, with `BatchMode=yes` and host key checking on. Its ssh control sockets are in `state_dir/mux` (mode 700).
- **Hosts** get nothing installed and nothing listening. A job runs as the user its host's ssh alias logs in as, with everything that user can do (including `sudo` if it needs no password). A host without `ssh` in the config is the daemon's machine itself, and its jobs run as the daemon's user.
- **lb is not a sandbox.** A job can read and change anything its user can on that host, see other jobs' files there, and use the shared `LB_CACHE`. Run only commands you'd run in a shell on every one of those machines. If you don't want a job anywhere near your files, give lb a separate user on the host (a `User` in the ssh alias) or a separate machine or VM.
- **Files on a host** live in `base_dir` (`~/.loadbearer` by default): `work/` (each job's checkout, deleted after the job), `cache/` (`--repo` mirrors and `--here` snapshots), `jobcache/` (`LB_CACHE`) and `run/` (pidfiles, and a copy of each running job's newest output, at most `max_log_mb`, and its exit code, so a restarted daemon can pick the job up; deleted once a daemon has seen the job end, or a day after it ended; an attempt the daemon lost touch with is killed and its files deleted once the host answers again). Workers set `base_dir` to mode 700, so other users on the host can't read your code or caches. (They leave it alone if you set `base_dir` to your home directory. On Windows the user profile's NTFS permissions apply instead.)
- **Private repos** (`--repo`) need git credentials on each host: a credential helper or a read-only deploy key. lb doesn't carry them.

## What leaves your machine

### What `--here` sends

`--here` sends your working tree as `git add -A` sees it: tracked files with their uncommitted changes, plus untracked files that are **not ignored** (`.gitignore`, `.git/info/exclude` and your global excludes all count). Ignored files are left out, and so is `.git` itself (the job gets a one-commit history).

lb does not treat `.env`, `*.pem` or `id_*` files specially. An untracked `.env` that is not in `.gitignore` **is sent**. To see what would go:

```sh
git status --short --untracked-files=all   # these, plus your tracked files
```

The snapshot goes to the daemon (`state_dir/snapshots`, deleted a day after no job needs it) and to each host that runs one of its jobs (`base_dir/cache/here`, deleted after two days unused). While building it, lb writes a temporary index file in the system temp dir (removed afterwards) and adds objects to your repository's object store, as `git add` would. Your index, branches and stash stay as they were.

### `--out` files

The worker packs the files that match the globs; the daemon keeps them in `state_dir/out/<id>.tar` until the CLI fetches them (then deletes them) or for a day. The CLI unpacks into `--out-dir` (the current directory by default). It writes only regular files and directories and refuses absolute paths and `..`, so a job can't write outside that directory or plant a symlink. It does overwrite files of the same name in it.

### Colab

Jobs that run on a Colab host run on Google's machines: their snapshot, `--env` and `--secret` values go there. See [Colab runtimes](#colab-runtimes) below.

## What the daemon keeps on disk

`state_dir` (`~/.local/state/loadbearer`) is private to your user. The daemon keeps it, `logs/`, `mux/`, `snapshots/` and `out/` at mode 700, and `jobs.json` and the log files at 600. It fixes these modes when it starts (state from older versions was created with the umask), and `lb doctor` fails its `state_dir` check if anything there is open to other users.

- `jobs.json` holds every job's spec: the command, the `--env` values, the repo URL. Anyone who can submit jobs can also read them through the API (`lb status --json`).
- `logs/<id>.log` holds each job's output, up to `max_log_mb`.
- Finished jobs are kept for `history_hours` (24 h; at most 50,000 of them, or 10 GB of their logs and `--out` files); then they, their logs and their `--out` files are deleted.

## `--secret`

`--secret NAME[=VALUE]` passes a value to the job as an environment variable, like `--env`, but:

- The daemon keeps it only in memory. It is never written to `jobs.json` or the daemon's log, and the API, `lb status` and `--json` show `NAME: "***"`. The daemon forgets it when the job ends.
- **Across restarts**: when the daemon runs as the systemd unit `lb init` installs, it also keeps the values of unfinished jobs in a memfd: memory with no file name, close-on-exec so jobs don't inherit it. It hands the memfd to systemd's file descriptor store for the unit (`FDSTORE=1`, allowed by `NotifyAccess=main` and `FileDescriptorStoreMax=1`). systemd hands the same memfd to the next daemon after a `systemctl restart` (what `lb restart` runs) or a crash, and drops it when the unit is stopped (`systemctl --user stop`), so values never outlive a stop. It is memory, not a file: like the daemon's own memory it can be swapped out, and root or the same user can read it through `/proc/<pid>/fd` of the daemon or of the systemd user manager, which is no more than they can already reach by reading the daemon's memory. systemd keeps the store across `systemctl restart`, a crash (`Restart=on-failure`), `daemon-reload` and `daemon-reexec`: checked on systemd 245, 249, 255 and 257 (Ubuntu 20.04 to 24.04, Debian 13), and end to end with `lb` itself on 252 and 255. It needs systemd 227 or newer, for the store's name.
- **Without the store**, values live and die with the daemon. That is the case when the daemon runs outside systemd (`lb serve` in a terminal, or WSL1, which has no systemd: nothing outside the daemon is there to hold the memory, and lb doesn't start a helper process to hold it), under a unit from an older `lb` (no `NotifyAccess=main`), or if it can't make the memfd or hand it to systemd. The daemon says which: in its log at startup, in `GET /health` (`secret_store`: `systemd`, `none` for a daemon run by hand, or `unavailable` for one under systemd without a store), in `lb doctor`'s `secrets` check (which fails only for `unavailable`), and in the `error` of every `secrets_lost` job, which also says when systemd had no store to hand back because the unit was stopped.
- `--secret NAME` (no value) reads it from your environment, so it stays out of your shell history and `ps`. `NAME=VALUE` puts it in both.
- It reaches the host on the ssh session's stdin, not on a command line, and isn't written to the host's disk by lb.
- A job that is running when the daemon restarts keeps running and keeps the value (the next daemon only follows it). A real stop (`systemctl --user stop`, Ctrl-C) kills it and it fails with `secrets_lost`. A job that is queued then, or that must run again after the restart, gets its values back from systemd's store; without the store it fails with `error_kind` `secrets_lost`; submit it again.

A secret is not hidden from the job or its host. The value travels to the daemon in the API request (in clear text if `--url` points at another machine over plain HTTP), the job can read it and print it into its log (and so into `run/<id>.out.*` on the host while the job runs), and root or the same user on the host can see it in the job's environment while it runs.

## Colab runtimes

A Colab runtime can't accept connections, so it calls in: its notebook starts an sshd on the runtime (listening on the runtime's loopback only) and opens a reverse ssh tunnel to the daemon's machine. The daemon then logs in through that tunnel at `root@127.0.0.1:<port>`. `lb colab setup` makes three key pairs in the colab dir (`~/.config/loadbearer/colab/`, mode 700, private keys 600):

- `tunnel_key`: the runtime logs in to the daemon's machine with it. Its line in `~/.ssh/authorized_keys` (ending `loadbearer-colab-tunnel`) allows **only** listening on the colab ports on `127.0.0.1`. It gets no shell, no other forwarding (`permitopen` to closed port 1 blocks `-L` to the lb API or anything else on loopback), and its only command is `tunnel-guard evict PORT`, which closes a stale tunnel an earlier runtime left on that port.
- `host_key`: the runtime's sshd host key, pinned in `colab/known_hosts`, so host key checking stays on for the runtime too.
- `daemon_key`: the daemon logs in to the runtime with it.

The runtime gets the private halves of `tunnel_key` and `host_key` through the `LB_COLAB` Colab secret (`lb colab secret`), never through the notebook file. **Anyone with that value can pose as your Colab runtime**: dial in, open the tunnel and receive the jobs that ask for `colab`, with their files, `--env` and `--secret` values. It does not let them run anything on the daemon's machine. Paste it only into Colab's Secrets panel. To replace the keys, delete `tunnel_key*` and `host_key*` in the colab dir, run `lb colab setup` again, restart the daemon and put the new `lb colab secret` in Colab.

Colab needs to reach the daemon machine's sshd, usually on its public address and port 22, and Colab's addresses aren't fixed. Keep that sshd on key-only logins (`PasswordAuthentication no`).

Colab jobs run as root on a machine Google controls.
