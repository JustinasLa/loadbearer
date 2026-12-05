#@title loadbearer: lend this runtime to lb
# Keep this cell running: lb sends jobs here while it runs. Stop the cell (or
# let it go idle) to disconnect. Needs the Colab secret LB_COLAB, from
# `lb colab secret` on your box, with notebook access switched on.
HOST = "colab"  #@param {type:"string"}
IDLE_RELEASE_MINUTES = 30  #@param {type:"integer"}

import base64, json, os, pathlib, shlex, shutil, socket, subprocess, time


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def lb_colab():
    host = os.environ.get("LB_COLAB_HOST", HOST)
    idle_limit = float(os.environ.get("LB_COLAB_IDLE_MINUTES", IDLE_RELEASE_MINUTES))
    secret = os.environ.get("LB_COLAB")
    if not secret:
        from google.colab import userdata
        secret = userdata.get("LB_COLAB")
    b = json.loads(base64.b64decode(secret.strip()))
    port = b["ports"].get(host)
    if port is None:
        raise SystemExit(
            f"lb: the secret has no host {host!r} (it has {sorted(b['ports'])}). "
            f"Run `lb colab setup --name {host}` on your box and paste the new `lb colab secret`."
        )

    root = pathlib.Path(os.environ.get("LB_COLAB_DIR", pathlib.Path.home() / ".lbcolab")).resolve()
    root.mkdir(parents=True, exist_ok=True)
    os.chmod(root, 0o700)

    def put(name, text):
        p = root / name
        p.write_text(text)
        os.chmod(p, 0o600)
        return str(p)

    host_key = put("host_key", b["host_key"])
    tunnel_key = put("tunnel_key", b["tunnel_key"])
    auth = put("authorized_keys", b["authorized_key"].strip() + "\n")
    known = put("known_hosts", b["known_hosts"])
    # Jobs arrive over ssh: give them the notebook's PATH and CUDA settings.
    env = {
        k: v
        for k, v in os.environ.items()
        if (k in ("PATH", "LD_LIBRARY_PATH", "LIBRARY_PATH") or k.startswith(("CUDA", "NVIDIA", "NCCL")))
        and "\n" not in v
    }
    put("env.sh", "".join(f"export {k}={shlex.quote(v)}\n" for k, v in sorted(env.items())))

    sshd = shutil.which("sshd") or "/usr/sbin/sshd"
    if not os.path.exists(sshd):
        print("lb: installing openssh-server (about 20 s) ...")
        subprocess.run(
            "apt-get -qq update && DEBIAN_FRONTEND=noninteractive apt-get -qq install -y openssh-server >/dev/null",
            shell=True,
            check=True,
        )
    if os.geteuid() == 0:
        os.makedirs("/run/sshd", exist_ok=True)
    # Some runtimes already run an sshd of their own (on 2222, for one), so
    # take a port nobody uses unless LB_COLAB_SSHD_PORT names one.
    sshd_port = int(os.environ.get("LB_COLAB_SSHD_PORT") or free_port())
    pidfile = root / "sshd.pid"
    if pidfile.exists():  # the cell ran before: replace that sshd
        subprocess.run(["kill", pidfile.read_text().strip()], capture_output=True)
        pidfile.unlink()
        time.sleep(0.5)
    conf = put(
        "sshd_config",
        f"""Port {sshd_port}
ListenAddress 127.0.0.1
HostKey {host_key}
AuthorizedKeysFile {auth}
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
UsePAM no
StrictModes no
PidFile {pidfile}
""",
    )
    subprocess.run([sshd, "-f", conf], check=True)
    # sshd forks before it binds the port, so its exit code says nothing about
    # that; it writes the pidfile once it listens.
    for _ in range(30):
        if pidfile.exists():
            break
        time.sleep(0.1)
    else:
        raise SystemExit(f"lb: sshd did not start on port {sshd_port}; is something else listening there?")

    def ssh(*args):
        return [
            "ssh", "-i", tunnel_key, "-p", str(b["ssh_port"]),
            "-o", "IdentitiesOnly=yes", "-o", f"UserKnownHostsFile={known}",
            "-o", "StrictHostKeyChecking=yes", "-o", "BatchMode=yes",
            "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=3",
            *args,
        ]

    dest = f"{b['user']}@{b['host']}"
    errlog = root / "tunnel.err"

    def connect():
        # Drop a tunnel a previous runtime left behind, then open ours.
        subprocess.run(ssh(dest, "evict", str(port)), capture_output=True, timeout=30)
        return subprocess.Popen(
            ssh("-N", "-o", "ExitOnForwardFailure=yes",
                "-R", f"127.0.0.1:{port}:127.0.0.1:{sshd_port}", dest),
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(errlog, "w"),
        )

    run_dir = pathlib.Path(os.environ.get("LB_COLAB_JOBS", pathlib.Path.home() / ".loadbearer" / "run"))

    def jobs_running():
        try:
            return sum(1 for p in run_dir.glob("*.pid") if p.stat().st_size > 0)
        except OSError:
            return 0

    gpu = subprocess.run(
        "nvidia-smi --query-gpu=name,memory.total --format=csv,noheader 2>/dev/null",
        shell=True, capture_output=True, text=True,
    ).stdout.strip().replace("\n", "; ")
    print(f"lb: this runtime is host {host!r} ({os.cpu_count()} cores, GPU: {gpu or 'none'}).")
    print(f"lb: run jobs with  lb run --requires {host} -- 'nvidia-smi'  (add --gpus 1 for a GPU of its own)")
    if idle_limit > 0:
        print(f"lb: releases the runtime after {idle_limit:g} idle minutes to save compute units.")

    tunnel = None
    idle_since = time.time()
    state = None
    try:
        while True:
            if tunnel is None or tunnel.poll() is not None:
                if tunnel is not None:
                    why = errlog.read_text().strip().splitlines()
                    print(f"lb: tunnel closed ({why[-1] if why else 'no reason given'}); reconnecting")
                    time.sleep(5)
                tunnel = connect()
                time.sleep(2)
            n = jobs_running()
            if n:
                idle_since = time.time()
            idle = (time.time() - idle_since) / 60
            now = "connected" if tunnel.poll() is None else "connecting"
            msg = f"{now}, {n} job(s) running" if n else f"{now}, idle"
            if msg != state:
                print(f"lb: {time.strftime('%H:%M:%S')} {msg}")
                state = msg
            if idle_limit > 0 and idle >= idle_limit:
                print(f"lb: idle for {idle_limit:g} minutes; releasing the runtime.")
                break
            time.sleep(5)
    except KeyboardInterrupt:
        print("lb: stopped; disconnecting.")
        idle_limit = 0
    finally:
        if tunnel is not None and tunnel.poll() is None:
            tunnel.terminate()
        if pidfile.exists():
            subprocess.run(["kill", pidfile.read_text().strip()], capture_output=True)
    if idle_limit > 0:
        try:
            from google.colab import runtime
            runtime.unassign()
        except ImportError:
            pass


lb_colab()
