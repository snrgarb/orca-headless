#!/usr/bin/env python3
"""Measure the orca-rs runtime for TC-14.

Run through packaging/bench/bench.sh, which chooses the binaries and output
paths. This module only measures: every orca-rs process runs in a temp data
folder that is removed afterwards, no real agent is started, and the optional
orcad comparison reads its existing processes and socket without writing.

The wire client is a raw unix socket speaking NDJSON, not the Node CLI, so no
Node startup time is included in any latency number.
"""

import argparse
import datetime
import json
import math
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

MIB = 1024 * 1024
FAKE_AGENTS = 10
# The one latency definition both columns use: the Orca unix protocol is one
# request per connection, so a call is connect -> send -> read the reply, the
# same sequence the stock CLI pays per invocation.
LATENCY_DEFINITION = (
    "one connection per request: connect, send one frame, read the reply, "
    "close (the same for orca-rs and orcad)"
)

FAKE_AGENT = """#!/bin/sh
# A fake Phase-1 agent for the benchmark: it holds a terminal open and never
# contacts a model or the network.
case "${1:-}" in
  --version|-v) echo "bench-fake-agent 1.0.0"; exit 0 ;;
esac
trap 'exit 0' TERM INT HUP
while :; do sleep 30; done
"""


class RuntimeClient:
    """One NDJSON request per unix-socket connection.

    The Orca unix protocol is one request per connection (the stock CLI opens
    the socket, sends one frame and reads the reply), so this client does the
    same: every call connects, sends, reads one reply and closes. Both the
    orca-rs and the orcad columns are therefore timed the same way, from
    connect() through the reply, which is what the CLI pays per invocation.
    """

    def __init__(self, endpoint, token, timeout=30.0):
        self.endpoint = endpoint
        self.token = token
        self.timeout = timeout
        self.next_id = 0

    def call(self, method, params=None):
        self.next_id += 1
        request = {
            "id": f"bench-{self.next_id}",
            "method": method,
            "authToken": self.token,
        }
        if params is not None:
            request["params"] = params
        payload = (json.dumps(request) + "\n").encode()
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        try:
            sock.connect(self.endpoint)
            sock.sendall(payload)
            reader = sock.makefile("rb")
            try:
                while True:
                    line = reader.readline()
                    if not line:
                        raise RuntimeError(
                            f"{method}: runtime closed the connection"
                        )
                    reply = json.loads(line)
                    if reply.get("_keepalive") is not None:
                        continue
                    if reply.get("id") != request["id"]:
                        continue
                    if reply.get("ok") is True:
                        return reply.get("result")
                    error = reply.get("error") or {}
                    raise RuntimeError(
                        f"{method} failed ({error.get('code')}): "
                        f"{error.get('message')}"
                    )
            finally:
                reader.close()
        finally:
            sock.close()


# ---------------------------------------------------------------------------
# Process inspection (read-only)
# ---------------------------------------------------------------------------


def read_rss(pid, proc_root="/proc"):
    try:
        with open(os.path.join(proc_root, str(pid), "status"), "r", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) * 1024
    except (FileNotFoundError, ProcessLookupError, ValueError):
        return None
    return None


def process_cmdline(pid, proc_root="/proc"):
    try:
        with open(os.path.join(proc_root, str(pid), "cmdline"), "rb") as handle:
            raw = handle.read()
    except (FileNotFoundError, ProcessLookupError):
        return []
    return [part.decode(errors="replace") for part in raw.split(b"\0") if part]


def process_uid(pid, proc_root="/proc"):
    """The owning uid of `/proc/<pid>`, or `None` when it is gone."""
    try:
        return os.stat(os.path.join(proc_root, str(pid))).st_uid
    except OSError:
        return None


def find_ptyd(data_dir):
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        args = process_cmdline(int(entry.name))
        if not args:
            continue
        if os.path.basename(args[0]) == "orca-ptyd" and data_dir in args:
            return int(entry.name)
    return None


def rss_sum(pids):
    total = 0
    measured = 0
    for pid in pids:
        value = read_rss(pid)
        if value is not None:
            total += value
            measured += 1
    return total if measured else None


# ---------------------------------------------------------------------------
# Statistics
# ---------------------------------------------------------------------------


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil(fraction * len(ordered)))
    return ordered[rank - 1]


def summarize(samples_ms):
    return {
        "count": len(samples_ms),
        "p50Ms": percentile(samples_ms, 0.50),
        "p95Ms": percentile(samples_ms, 0.95),
        "minMs": min(samples_ms) if samples_ms else None,
        "maxMs": max(samples_ms) if samples_ms else None,
    }


def timed_call(client, method, params=None):
    """Milliseconds for one call, connect through reply.

    `RuntimeClient.call` opens a new connection per request, so this measures
    what the stock CLI pays per invocation, not a warm persistent connection.
    """
    start = time.monotonic()
    client.call(method, params)
    return (time.monotonic() - start) * 1000.0


# ---------------------------------------------------------------------------
# orca-rs measurement
# ---------------------------------------------------------------------------


def isolated_env(home, fake_agents, ptyd):
    return {
        "PATH": f"{fake_agents}:/usr/bin:/bin",
        "HOME": home,
        "TMPDIR": os.path.join(home, "tmp"),
        "XDG_CONFIG_HOME": os.path.join(home, "xdg"),
        "XDG_RUNTIME_DIR": os.path.join(home, "xdg/run"),
        "ORCA_PTYD_BIN": ptyd,
        "LANG": "C.UTF-8",
    }


def wait_for_runtime(data_dir, deadline):
    runtime_file = os.path.join(data_dir, "orca-runtime.json")
    last_error = None
    while time.monotonic() < deadline:
        try:
            with open(runtime_file, "r", encoding="utf-8") as handle:
                info = json.load(handle)
        except (FileNotFoundError, json.JSONDecodeError) as error:
            last_error = error
            time.sleep(0.005)
            continue
        endpoint = None
        for transport in info.get("transports", []):
            if transport.get("kind") == "unix":
                endpoint = transport.get("endpoint")
        if endpoint:
            try:
                client = RuntimeClient(endpoint, info["authToken"])
                client.call("status.get")
                return info, client
            except (OSError, RuntimeError) as error:
                last_error = error
        time.sleep(0.005)
    raise RuntimeError(f"runtime did not answer status.get: {last_error}")


def git(repo, *args):
    env = {
        "PATH": "/usr/bin:/bin",
        "GIT_AUTHOR_NAME": "orca-rs bench",
        "GIT_AUTHOR_EMAIL": "bench@example.invalid",
        "GIT_COMMITTER_NAME": "orca-rs bench",
        "GIT_COMMITTER_EMAIL": "bench@example.invalid",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_SYSTEM": "/dev/null",
    }
    subprocess.run(
        ["git", *args],
        cwd=repo,
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def measure_orca_rs(args, workdir):
    data_dir = os.path.join(workdir, "data")
    home = os.path.join(workdir, "home")
    repo = os.path.join(workdir, "repo")
    fake_agents = os.path.join(workdir, "fake-agents")
    for directory in (data_dir, home, repo, fake_agents,
                      os.path.join(home, "tmp"), os.path.join(home, "xdg/run")):
        os.makedirs(directory, exist_ok=True)
    for name in ("claude", "codex", "opencode"):
        path = os.path.join(fake_agents, name)
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(FAKE_AGENT)
        os.chmod(path, 0o755)

    git(repo, "init", "-q", "-b", "main")
    git(repo, "commit", "-q", "--allow-empty", "-m", "init")

    log_path = os.path.join(workdir, "serve.log")
    log = open(log_path, "wb")
    env = isolated_env(home, fake_agents, args.ptyd)
    started = time.monotonic()
    try:
        process = subprocess.Popen(
            [args.binary, "serve", "--data-dir", data_dir],
            env=env,
            cwd=workdir,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
        )
    except OSError:
        log.close()
        raise
    ptyd_pid = None
    results = {}
    try:
        try:
            info, client = wait_for_runtime(data_dir, started + 30)
        except Exception:
            log.flush()
            with open(log_path, "r", encoding="utf-8", errors="replace") as handle:
                tail = "".join(handle.readlines()[-40:])
            raise RuntimeError(f"orca-rs did not start:\n{tail}") from None
        results["startupMs"] = (time.monotonic() - started) * 1000.0

        # One worktree for the benchmark terminal and the fake agents.
        repo_row = client.call("repo.add", {"path": repo})["repo"]
        worktree = client.call(
            "worktree.create",
            {"repo": f"name:{repo_row['name']}", "name": "bench", "branch": "bench"},
        )["worktree"]

        terminal = client.call(
            "terminal.create",
            {
                "worktree": f"id:{worktree['id']}",
                "title": "bench-scrollback",
                "focus": False,
                "command": "seq 1 20000; sleep 600",
            },
        )["terminal"]
        handle = terminal["handle"]
        # Wait for the whole sequence to be in the daemon's scrollback ring.
        # The shell echoes the typed command, so no text marker can be trusted;
        # 20000 lines of `seq` is a little over 108 KiB.
        deadline = time.monotonic() + 30
        scrollback_bytes = 0
        while time.monotonic() < deadline:
            page = client.call("terminal.read", {"terminal": handle, "limit": 5000})
            scrollback_bytes = int(page["terminal"]["latestCursor"])
            if scrollback_bytes > 100_000:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError(
                f"the benchmark terminal produced only {scrollback_bytes} bytes"
            )

        ptyd_pid = find_ptyd(data_dir)
        time.sleep(args.settle)
        runtime_rss = read_rss(process.pid)
        ptyd_rss = read_rss(ptyd_pid) if ptyd_pid else None
        results["idle"] = {
            "runtimePid": process.pid,
            "ptydPid": ptyd_pid,
            "runtimeRssBytes": runtime_rss,
            "ptydRssBytes": ptyd_rss,
            "sumRssBytes": rss_sum([process.pid, ptyd_pid] if ptyd_pid else [process.pid]),
            "settleSeconds": args.settle,
        }

        status_samples = []
        for _ in range(args.calls):
            status_samples.append(timed_call(client, "status.get"))
        results["statusGet"] = summarize(status_samples)

        read_samples = []
        for _ in range(args.calls):
            read_samples.append(
                timed_call(client, "terminal.read", {"terminal": handle, "limit": 5000})
            )
        results["terminalRead"] = summarize(read_samples)
        results["terminalRead"]["scrollbackBytes"] = scrollback_bytes

        launched = 0
        for index in range(FAKE_AGENTS):
            client.call(
                "agent.launch",
                {
                    "agent": "claude",
                    "launchSource": "cli",
                    "presentation": "background",
                    "target": {"kind": "existing", "worktree": f"id:{worktree['id']}"},
                },
            )
            launched += 1
        listed = client.call("agent.list", {})
        time.sleep(args.agent_duration)
        runtime_rss = read_rss(process.pid)
        ptyd_rss = read_rss(ptyd_pid) if ptyd_pid else None
        results["agents"] = {
            "count": launched,
            "listed": len(listed.get("agents", [])),
            "durationSeconds": args.agent_duration,
            "runtimeRssBytes": runtime_rss,
            "ptydRssBytes": ptyd_rss,
            "sumRssBytes": rss_sum([process.pid, ptyd_pid] if ptyd_pid else [process.pid]),
        }
        results["runtimeId"] = info.get("runtimeId")
    finally:
        if ptyd_pid:
            try:
                os.kill(ptyd_pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        log.close()
        kill_marked_processes(workdir)
    return results


def kill_marked_processes(workdir):
    """Belt and braces: nothing that runs from this run's temp folder survives."""
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == os.getpid():
            continue
        args = process_cmdline(pid)
        marked = any(workdir in arg for arg in args)
        if not marked:
            try:
                marked = os.readlink(f"/proc/{pid}/cwd").startswith(workdir)
            except OSError:
                marked = False
        if marked:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


class Terminated(Exception):
    """Raised by the SIGTERM/SIGHUP handler so cleanup still runs."""


def _raise_terminated(signum, _frame):
    raise Terminated(f"received {signal.Signals(signum).name}")


def install_signal_handlers():
    """Turn SIGTERM and SIGHUP into an exception, like Ctrl-C already is."""
    signal.signal(signal.SIGTERM, _raise_terminated)
    signal.signal(signal.SIGHUP, _raise_terminated)


def cleanup_workdir(workdir):
    """Kill anything left from this run and remove its temp folder."""
    if not workdir:
        return
    kill_marked_processes(workdir)
    for _ in range(10):
        shutil.rmtree(workdir, ignore_errors=True)
        if not os.path.exists(workdir):
            return
        time.sleep(0.05)
    # A file written after the last sweep can still be there; make the tree
    # writable and try once more, because a leftover temp dir is a bug.
    for root, directories, files in os.walk(workdir):
        for name in directories + files:
            try:
                os.chmod(os.path.join(root, name), 0o700)
            except OSError:
                pass
    shutil.rmtree(workdir, ignore_errors=True)


# ---------------------------------------------------------------------------
# orcad comparison (opt-in, read-only)
# ---------------------------------------------------------------------------

# Process role -> the script path that identifies it. Matching the full
# `.../orcad/<name>` path (not a bare substring) keeps a shell command that
# merely mentions `session-scanner`, or an unrelated `--supervise` flag, out of
# the comparison. The command line itself is never recorded, because orcad's
# carries the pairing address and IPs.
ORCAD_ROLES = (
    ("/orcad/orcad-server.js", "orcad-server"),
    ("/orcad/daemon-entry.js", "pty-daemon"),
    ("/orcad/session-scanner-service-entry.js", "session-scanner"),
)


def classify_orcad_role(args):
    """The orcad role for one command line, or None when it is not orcad."""
    for argument in args:
        for marker, label in ORCAD_ROLES:
            if argument.endswith(marker):
                return label
        if argument.endswith("/orcad/out/cli/index.js"):
            # The supervisor wrapper counts only when it really serves.
            if "serve" in args and "--supervise" in args:
                return "supervisor"
    return None


def redact_home(text, home=None):
    """Replace the current user's home path with `~` in an error message."""
    if not text:
        return text
    home = os.path.expanduser("~") if home is None else home
    if home and home != "/":
        return text.replace(home, "~")
    return text


def find_orcad_processes(proc_root="/proc", uid=None, owned_by=None):
    """Every orcad process owned by this user: role and RSS.

    On a multi-user host another account's orcad is a different runtime with a
    different pairing address and socket, so counting it makes the comparison
    meaningless. `owned_by(pid)` is an injection seam for tests, because a fake
    `/proc` fixture cannot carry real ownership without root.
    """
    if uid is None:
        uid = os.geteuid()
    if owned_by is None:
        owned_by = lambda pid: process_uid(pid, proc_root)
    found = []
    for entry in os.scandir(proc_root):
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if owned_by(pid) != uid:
            continue
        args = process_cmdline(pid, proc_root)
        role = classify_orcad_role(args)
        if role is None:
            continue
        found.append({"pid": pid, "role": role, "rssBytes": read_rss(pid, proc_root)})
    found.sort(key=lambda row: row["pid"])
    return found


def orcad_status_latency(home, calls):
    """Time status.get on orcad's existing socket, exactly as the stock CLI reads it."""
    runtime_file = os.path.join(home, ".config", "orca", "orca-runtime.json")
    try:
        with open(runtime_file, "r", encoding="utf-8") as handle:
            info = json.load(handle)
    except (FileNotFoundError, json.JSONDecodeError) as error:
        return None, redact_home(f"no readable {runtime_file}: {error}")
    endpoint = None
    for transport in info.get("transports", []):
        if transport.get("kind") == "unix":
            endpoint = transport.get("endpoint")
    if not endpoint:
        return None, "orca-runtime.json advertises no unix transport"
    samples = []
    try:
        client = RuntimeClient(endpoint, info["authToken"])
        for _ in range(calls):
            samples.append(timed_call(client, "status.get"))
    except (OSError, RuntimeError) as error:
        return None, redact_home(
            f"could not query the live orcad socket read-only: {error}"
        )
    return summarize(samples), None


def measure_orcad(calls):
    processes = find_orcad_processes()
    status, reason = orcad_status_latency(os.path.expanduser("~"), calls)
    return {
        "source": "read-only: existing processes' /proc/<pid>/status and orcad's existing unix socket; process command lines are redacted (role only)",
        "processes": processes,
        "totalRssBytes": rss_sum([row["pid"] for row in processes]),
        "statusGet": status,
        "unavailableReason": reason,
        "startup": "not measured (orca-rs only)",
        "agents": "not measured (orca-rs only)",
    }


# ---------------------------------------------------------------------------
# Output
# ---------------------------------------------------------------------------


def write_new_file(path, text):
    """Create a result file, refusing to replace one that already exists.

    `x` makes the existence check and the create one atomic step, so a
    concurrent writer cannot slip a file in between; the old `w` opened for
    truncation before checking.
    """
    try:
        with open(path, "x", encoding="utf-8") as handle:
            handle.write(text)
    except FileExistsError:
        raise SystemExit(f"bench_client: refusing to overwrite {path}") from None


def megabytes(value):
    return "n/a" if value is None else f"{value / MIB:.1f}"


def millis(value):
    return "n/a" if value is None else f"{value:.2f}"


def markdown(report):
    orca = report["orcaRs"]
    orcad = report.get("orcad")
    orcad_rss = None
    orcad_p50 = None
    orcad_p95 = None
    if orcad:
        orcad_rss = orcad.get("totalRssBytes")
        if orcad.get("statusGet"):
            orcad_p50 = orcad["statusGet"]["p50Ms"]
            orcad_p95 = orcad["statusGet"]["p95Ms"]
    lines = [
        f"# orca-rs benchmark — {report['date']} on {report['host']}",
        "",
        f"Mode: quick={report['mode']['quick']}, settle={report['mode']['settleSeconds']} s, "
        f"status/read calls={report['mode']['calls']}, "
        f"agent hold={report['mode']['agentDurationSeconds']} s, "
        f"{FAKE_AGENTS} fake agents.",
        "",
        "| Metric | orca-rs | orcad (read-only) |",
        "|---|---|---|",
        f"| Idle RSS, serve + ptyd (MB) | {megabytes(orca['idle']['sumRssBytes'])} | {megabytes(orcad_rss)} |",
        f"| Startup, exec → runtime file + `status.get` (ms) | {millis(orca['startupMs'])} | not measured |",
        f"| `status.get` p50 (ms) | {millis(orca['statusGet']['p50Ms'])} | {millis(orcad_p50)} |",
        f"| `status.get` p95 (ms) | {millis(orca['statusGet']['p95Ms'])} | {millis(orcad_p95)} |",
        f"| `terminal.read` p50 (ms), 20k-line scrollback | {millis(orca['terminalRead']['p50Ms'])} | not measured |",
        f"| `terminal.read` p95 (ms) | {millis(orca['terminalRead']['p95Ms'])} | not measured |",
        f"| RSS with {FAKE_AGENTS} fake agents after {orca['agents']['durationSeconds']} s (MB) | {megabytes(orca['agents']['sumRssBytes'])} | not measured |",
        "",
        "Notes:",
        f"- Latency is timed as {LATENCY_DEFINITION}.",
        "- orca-rs ran in a temp data folder with fake `claude`/`codex`/`opencode` binaries; no real agent or model was used.",
        "- Startup and the 10-agent RSS are orca-rs only: orcad's startup cannot be measured without restarting the live service.",
        "- The orcad column is opt-in and read-only: existing process RSS from `/proc/<pid>/status`, and `status.get` timed over orcad's existing unix socket with the token from `~/.config/orca/orca-runtime.json`.",
        "- orcad processes are listed by role and RSS only; their command lines carry the pairing address, so they are redacted.",
    ]
    if orcad:
        if orcad.get("unavailableReason"):
            lines.append(f"- orcad comparison unavailable: {orcad['unavailableReason']}")
        else:
            lines.append(
                f"- orcad processes measured: {len(orcad.get('processes', []))}."
            )
    else:
        lines.append("- orcad comparison was not requested (`--compare-orcad`).")
    lines.append("")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description="orca-rs TC-14 benchmark")
    parser.add_argument("--binary", required=True, help="path to orca-rs")
    parser.add_argument("--ptyd", required=True, help="path to orca-ptyd")
    parser.add_argument("--calls", type=int, default=200)
    parser.add_argument("--settle", type=float, default=5.0)
    parser.add_argument("--agent-duration", type=float, default=600.0)
    parser.add_argument("--compare-orcad", action="store_true")
    parser.add_argument("--quick", action="store_true")
    parser.add_argument("--json-out")
    parser.add_argument("--markdown-out")
    args = parser.parse_args()
    install_signal_handlers()

    workdir = None
    started = time.monotonic()
    try:
        workdir = tempfile.mkdtemp(prefix="orca-rs-bench-")
        orca = measure_orca_rs(args, workdir)
        report = {
            "date": datetime.date.today().isoformat(),
            "host": socket.gethostname(),
            "generatedAt": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
            "elapsedSeconds": round(time.monotonic() - started, 2),
            "latencyDefinition": LATENCY_DEFINITION,
            "mode": {
                "quick": args.quick,
                "calls": args.calls,
                "settleSeconds": args.settle,
                "agentDurationSeconds": args.agent_duration,
            },
            "orcaRs": orca,
            "orcad": measure_orcad(args.calls) if args.compare_orcad else None,
        }
        text = markdown(report)
        if args.json_out:
            write_new_file(
                args.json_out,
                json.dumps(report, indent=2, sort_keys=True) + "\n",
            )
        if args.markdown_out:
            write_new_file(args.markdown_out, text)
    finally:
        # Runs for a normal exit, an error, Ctrl-C, SIGTERM and SIGHUP, so an
        # interrupted run never leaves a temp dir or a process behind.
        cleanup_workdir(workdir)
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except Terminated as terminated:
        sys.stderr.write(f"bench_client: {terminated}; cleaned up\n")
        sys.exit(143)
