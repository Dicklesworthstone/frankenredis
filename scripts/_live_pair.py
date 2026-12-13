"""Launch one isolated FrankenRedis and one Redis 7.2.4 for a live comparison."""

import argparse
from contextlib import ExitStack, closing, contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from rc2_whole_system_qualification import (
    DEFAULT_FR, DEFAULT_REDIS, ROOT, RespClient, RespError,
    sha256_file, stop_proc, wait_port_ready,
)


class Connection:
    """Keep the per-gate reply formats, share socket ownership and timeouts."""

    def __init__(self, stream):
        self.s = stream
        self.b = b""

    @classmethod
    @contextmanager
    def connect(cls, port, timeout=8, *, read_timeout=None):
        with socket.create_connection(("127.0.0.1", port), timeout=timeout) as stream:
            if read_timeout is not None:
                stream.settimeout(read_timeout)
            yield cls(stream)


def receive(sock, size):
    chunk = sock.recv(size)
    if not chunk:
        raise EOFError("connection closed before a complete reply")
    return chunk


def require_ok(client, *args):
    reply = client.cmd(*args)
    if reply != ("+", "OK"):
        raise RespError(f"{args[:2]} failed: {reply!r}")


def read_encoding(client, key):
    kind, value = client.cmd("OBJECT", "ENCODING", key)
    if kind != "$" or not isinstance(value, bytes) or not value:
        raise RespError(f"missing encoding for {key!r}: {(kind, value)!r}")
    return value


def check_cases(expected, candidate, oracle):
    ids = list(expected)
    if not ids:
        raise ValueError("empty selection")
    if len(set(ids)) != len(ids):
        raise ValueError("duplicate comparison IDs")
    for role, results in (("candidate", candidate), ("oracle", oracle)):
        if list(results) != ids:
            raise ValueError(f"{role} unmatched comparison IDs")
    print("COMPARED " + json.dumps(ids, separators=(",", ":")))


def select_binary(role, selected, defaults):
    if selected is None:
        path = next((p for p in defaults if p.is_file()), None)
        if path is None:
            raise ValueError(f"{role} discovery failed, supply --bin and --redis-bin")
    else:
        path = Path(selected)
    if not path.exists():
        raise ValueError(f"{role} missing: {path}")
    if not path.is_file() or not os.access(path, os.X_OK):
        raise ValueError(f"{role} not executable: {path}")
    return path.resolve(strict=True)


def snapshot_binaries(directory, candidate, oracle):
    """Keep the same executables across all checks even if target/ is rebuilt."""
    directory.mkdir(mode=0o700)
    pinned = []
    for (binary, digest), name in ((candidate, "frankenredis"), (oracle, "redis-server")):
        path = directory / name
        with binary.open("rb") as src, path.open("xb") as dst:
            shutil.copyfileobj(src, dst)
        if sha256_file(path) != digest:
            raise ValueError(f"{name} changed during staging")
        path.chmod(0o500)
        pinned.append((path, digest))
    return tuple(pinned)


def read_object(path):
    try:
        value = json.loads(path.read_bytes())
    except ValueError as exc:
        raise ValueError(f"{path}: invalid JSON: {exc}") from exc
    if not isinstance(value, dict):
        raise ValueError(f"{path}: expected a JSON object")
    return value


def check_report_binaries(directory):
    """Bind the two independently written JSON reports to the live run."""
    candidate = sha256_file(directory / "bin/frankenredis")
    oracle = sha256_file(directory / "bin/redis-server")
    lines = (directory / "live.log").read_text().splitlines()
    verdict = rf"PASS: [1-9]\d* live comparisons, candidate={candidate} oracle={oracle}"
    if not lines or not re.fullmatch(verdict, lines[-1]) or candidate == oracle:
        raise ValueError("live comparison binary mismatch")
    for name in ("rc2_whole_system_qualification", "memory_calibration_gate"):
        report = read_object(directory / f"{name}_report.json")
        if (report.get("all_passed") is not True
                or report.get("fr_elf_sha256") != candidate
                or report.get("redis_elf_sha256") != oracle):
            raise ValueError(f"{name} unsuccessful or binary mismatch")


def binaries(argv=None, *, description=None, allow_snapshot=False):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--bin", default=os.environ.get("FR_BIN"),
                        help="trusted FrankenRedis executable (defaults to FR_BIN)")
    parser.add_argument("--redis-bin", default=os.environ.get("REDIS_BIN"),
                        help="trusted Redis 7.2.4 executable (defaults to REDIS_BIN)")
    parser.add_argument("--fr-sha256")
    parser.add_argument("--redis-sha256")
    if allow_snapshot:
        parser.add_argument("--snapshot-dir", type=Path,
                            help="stage verified executables in a new private directory")
    args = parser.parse_args(argv)
    fr = select_binary("candidate", args.bin, (
        DEFAULT_FR, ROOT / "target/release/frankenredis", ROOT / "target/debug/frankenredis",
        Path("/data/tmp/cargo-target/release/frankenredis"),
        Path("/data/tmp/cargo-target/debug/frankenredis"),
    ))
    rd = select_binary("oracle", args.redis_bin, (
        DEFAULT_REDIS, ROOT / "legacy_redis_code/src/redis-server",
    ))
    fhash, rhash = sha256_file(fr), sha256_file(rd)
    if fhash == rhash:
        raise ValueError("duplicate roles: identical executables")
    for role, digest, supplied in (("candidate", fhash, args.fr_sha256),
                                   ("oracle", rhash, args.redis_sha256)):
        if supplied is not None and supplied != digest:
            raise ValueError(f"{role} SHA-256 mismatch")
    if allow_snapshot and args.snapshot_dir:
        return snapshot_binaries(args.snapshot_dir.absolute(), (fr, fhash), (rd, rhash))
    return (fr, fhash), (rd, rhash)


@contextmanager
def child(argv, work, env, *, cwd=None):
    with (work / "server.log").open("xb") as log, subprocess.Popen(
        argv, cwd=cwd or work, env=env, stdout=log, stderr=subprocess.STDOUT,
    ) as proc:
        try:
            yield proc
        finally:
            stop_proc(proc)


def require_server_pid(client, pid):
    server = client.cmd_ok("INFO", "server")
    if not isinstance(server, bytes) or f"process_id:{pid}".encode() not in server.splitlines():
        raise RuntimeError(f"server PID mismatch, expected process {pid}")
    return server


def benchmark_child(action, host, port, pid, binary):
    """Keep the ownership check and the benchmark reset on the same connection."""
    if action not in ("ready", "reset") or pid <= 1:
        raise ValueError("invalid benchmark child arguments")
    deadline = time.monotonic() + 10
    while True:
        try:
            client = RespClient(port, host, timeout=2)
            break
        except ConnectionRefusedError:
            os.kill(pid, 0)
            if action != "ready" or time.monotonic() >= deadline:
                raise
            time.sleep(0.05)
    with closing(client):
        require_server_pid(client, pid)
        if sys.platform.startswith("linux"):
            proc = Path(f"/proc/{pid}")
            status = (proc / "status").read_text().splitlines()
            if not any(row.split() == ["PPid:", str(os.getppid())] for row in status):
                raise RuntimeError("benchmark server is not a child of the calling process")
            if not (proc / "exe").samefile(binary):
                raise RuntimeError("benchmark executable mismatch")
        else:
            parent = subprocess.check_output(
                ["ps", "-o", "ppid=", "-p", str(pid)], text=True, timeout=3,
            )
            if int(parent) != os.getppid():
                raise RuntimeError("benchmark server is not a child of the calling process")
        if action == "reset":
            require_ok(client, "FLUSHALL")
            print(f"reset verified child pid={pid}")
        else:
            print(sha256_file(binary))


def start(stack, role, binary, digest, debug, env, defaults, *, port=None, extra_args=(),
          data_dir=None, config=None):
    work = Path(tempfile.mkdtemp(prefix=f"fr-{role}-"))
    flag = "--help" if role == "candidate" else "--version"
    info = subprocess.run([binary, flag], cwd=work, env=env, timeout=5,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    pattern = rb"(?i)^frankenredis\b" if role == "candidate" else rb"^Redis server v=7\.2\.4\b"
    if info.returncode or not re.search(pattern, info.stdout):
        raise ValueError(f"{role} wrong binary or version: {binary}")

    if port is None:
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
    argv = [binary]
    if config is not None:
        argv.extend([config] if role == "oracle" else ["--config", config])
    argv.extend(["--bind", "127.0.0.1", "--port", str(port)])
    if not defaults:
        argv.extend(["--save", "", "--appendonly", "no"])
    elif role == "oracle":
        argv.extend(["--save", ""])
    if debug:
        argv.extend(["--enable-debug-command", "yes"])
    argv.extend(extra_args)
    proc = stack.enter_context(child(argv, work, env, cwd=data_dir))
    try:
        wait_port_ready(port, proc, timeout=12)
    except (TimeoutError, RuntimeError) as exc:
        raise type(exc)(f"{role} startup failed, see {work / 'server.log'}: {exc}") from exc
    with closing(RespClient(port, timeout=2)) as client:
        server = require_server_pid(client, proc.pid)
        if role == "oracle" and b"redis_version:7.2.4" not in server.splitlines():
            raise RuntimeError("oracle version mismatch")
    executable = Path(f"/proc/{proc.pid}/exe") if sys.platform.startswith("linux") else binary
    if sha256_file(executable) != digest:
        raise RuntimeError(f"{role} running executable SHA-256 mismatch")
    print(f"STARTED {role} pid={proc.pid} sha256={digest}", flush=True)
    return proc, port


@contextmanager
def live_pair(*, debug=False, env=None, defaults=False):
    try:
        candidate, oracle = binaries()
        with ExitStack() as stack:
            fp, first = start(stack, "candidate", *candidate, debug, env, defaults)
            rp, second = start(stack, "oracle", *oracle, debug, env, defaults)
            yield first, second
            for role, proc in (("candidate", fp), ("oracle", rp)):
                if proc.poll() is not None:
                    raise RuntimeError(f"{role} exited early: {proc.returncode}")
    except (TimeoutError, subprocess.TimeoutExpired) as exc:
        print(f"TIMEOUT: {exc}", file=sys.stderr)
        raise SystemExit(3) from exc
    except (ValueError, RuntimeError, OSError, EOFError, RespError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        raise SystemExit(2) from exc


# Minimum sizes of the independent comparisons already exercised in each gate.
GATES = {
    "acl_semantics": 33, "sort_semantics": 29, "large_pipeline_drain": 6,
    "active_expire_reaping": 3, "config_persistence_reload": 13,
    "object_encoding_boundary": 23, "index_range_boundary": 670,
    "reload_encoding_survival": 18, "aof_appendonly_cli_restart": 26,
    "replication_cross_compat": 5, "blocking_fairness": 185,
    "cluster_admin_parity": 104,
}


def verify_output(output, minimum, candidate, oracle, expected_ids=None, starts_per_role=1):
    lines = output.splitlines()
    if any(line.startswith(("FAIL", "SKIP", "TIMEOUT")) for line in lines):
        raise ValueError("unsuccessful gate output")
    pids = set()
    if starts_per_role < 1 or sum(line.startswith("STARTED ") for line in lines) != 2 * starts_per_role:
        raise ValueError("process identity count mismatch")
    for role, digest in (("candidate", candidate), ("oracle", oracle)):
        starts = [line for line in lines if line.startswith(f"STARTED {role} ")]
        if len(starts) != starts_per_role:
            raise ValueError(f"{role} process identity count mismatch")
        for line in starts:
            match = re.fullmatch(rf"STARTED {role} pid=([1-9]\d*) sha256={digest}", line)
            if not match or match[1] in pids:
                raise ValueError(f"{role} process identity missing, duplicate or inconsistent")
            pids.add(match[1])
    rows = [line.removeprefix("COMPARED ") for line in lines if line.startswith("COMPARED ")]
    if len(rows) != 1:
        raise ValueError("missing or duplicate comparison record")
    try:
        ids = json.loads(rows[0])
    except json.JSONDecodeError as exc:
        raise ValueError("malformed comparison record") from exc
    if (not isinstance(ids, list) or not ids or len(ids) < minimum
            or any(type(i) not in (int, str) or i == "" for i in ids) or len(set(ids)) != len(ids)):
        raise ValueError("invalid or incomplete comparison IDs")
    if expected_ids is not None and ids != expected_ids:
        raise ValueError("comparison IDs differ from the selected cases")
    if not lines[-1].startswith(("OK: ", "PASS — ")):
        raise ValueError("missing final verdict")
    return len(ids)


def run_required():
    (fr, fhash), (rd, rhash) = binaries(allow_snapshot=True)
    total = 0
    for name, minimum in GATES.items():
        expected = None
        starts = 1
        if name == "blocking_fairness":
            import blocking_fairness_gate as blocking
            expected = blocking.case_ids(blocking.load_cases())
        elif name == "aof_appendonly_cli_restart":
            import aof_appendonly_cli_restart_gate as aof
            cases = aof.load_cases()
            expected = aof.case_ids(cases)
            starts = 2 * len(aof.ARMS) + len(cases)
        elif name == "replication_cross_compat":
            import replication_cross_compat_gate as replication
            cases = replication.load_cases()
            expected = replication.case_ids(cases)
            starts = len(cases) + len(replication.DIRECTIONS)
        elif name == "cluster_admin_parity":
            import cluster_admin_parity_gate as admin
            expected = admin.case_ids()
        result = subprocess.run(
            [sys.executable, "-B", str(ROOT / "scripts" / f"{name}_gate.py"),
             "--bin", str(fr), "--redis-bin", str(rd), "--fr-sha256", fhash, "--redis-sha256", rhash],
            cwd=ROOT, capture_output=True, text=True, timeout=90,
        )
        if result.returncode:
            print(f"{name} failed: {result.stdout}{result.stderr}", file=sys.stderr)
            return result.returncode
        total += verify_output(result.stdout, minimum, fhash, rhash, expected, starts)
        if any(arg.split("=", 1)[0] == "--snapshot-dir" for arg in sys.argv[1:]):
            for line in result.stdout.splitlines():
                if line.startswith(("STARTED ", "COMPARED ")):
                    print(line)
        print(f"{name}: {result.stdout.splitlines()[-1]}")
    if not total:
        raise ValueError("empty gate inventory")
    print(f"PASS: {total} live comparisons, candidate={fhash} oracle={rhash}")
    return 0


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "--check-report-binaries":
            check_report_binaries(Path(sys.argv[2]))
            sys.exit(0)
        if len(sys.argv) == 7 and sys.argv[1] == "--benchmark-child":
            benchmark_child(sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5]),
                            Path(sys.argv[6]))
            sys.exit(0)
        sys.exit(run_required())
    except subprocess.TimeoutExpired as exc:
        print(f"TIMEOUT: {exc}", file=sys.stderr)
        sys.exit(3)
    except (OSError, ValueError, EOFError, RuntimeError, RespError, subprocess.CalledProcessError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(2)
