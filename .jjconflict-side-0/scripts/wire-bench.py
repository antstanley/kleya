#!/usr/bin/env python3
"""Time the remote wire path with the wire_bench test binary.

Build the binary with `cargo test --release -p kleya-cli --test wire_bench
--no-run`, pair it with a box as its header describes, then run on the
operator host:

  wire-bench.py throughput BIN INSTANCE OUT SHA256 -- cat /dev/shm/random-1g
  wire-bench.py upload BIN INSTANCE FILE SHA256
  wire-bench.py latency BIN INSTANCE SAMPLES -- echo ok
  wire-bench.py echo BIN INSTANCE SAMPLES
  wire-bench.py lines BIN INSTANCE SAMPLES

`throughput` redirects stdout to OUT as a shell would and checks its digest.
`upload` feeds FILE to stdin of a remote `sha256sum` and checks its answer.
`latency` times process start to the first stdout byte and to exit. `echo`
opens `cat` under a remote PTY and times each typed byte to its echo.
`lines` does the same through pipes, a line at a time, as a harness that
talks over stdin and stdout would.
HOME and KLEYA_NO_DAEMON are passed through to the binary.
"""
import hashlib
import os
import pty
import select
import statistics
import subprocess
import sys
import time


def spread(name, values):
    values = sorted(values)
    tenth = len(values) // 10
    print(
        f"{name}: n={len(values)} median={statistics.median(values):.1f}ms "
        f"p10={values[tenth]:.1f}ms p90={values[-1 - tenth]:.1f}ms "
        f"min={values[0]:.1f}ms max={values[-1]:.1f}ms"
    )


def throughput(binary, instance, out, expected, argv):
    began = time.monotonic()
    with open(out, "wb") as sink:
        child = subprocess.Popen([binary, "exec", instance, *argv], stdout=sink)
        _, status, usage = os.wait4(child.pid, 0)
    took = time.monotonic() - began
    digest = hashlib.sha256()
    size = 0
    with open(out, "rb") as data:
        while chunk := data.read(1 << 20):
            digest.update(chunk)
            size += len(chunk)
    verdict = "ok" if digest.hexdigest() == expected else "MISMATCH"
    print(
        f"bytes={size} seconds={took:.2f} MiB/s={size / took / 2**20:.1f} "
        f"Mbit/s={size * 8 / took / 1e6:.0f} cpu_user={usage.ru_utime:.2f}s "
        f"cpu_sys={usage.ru_stime:.2f}s status={os.waitstatus_to_exitcode(status)} "
        f"sha256={verdict}"
    )
    return verdict == "ok" and status == 0


def upload(binary, instance, path, expected):
    began = time.monotonic()
    with open(path, "rb") as source:
        child = subprocess.Popen(
            [binary, "exec", instance, "/usr/bin/sha256sum"],
            stdin=source,
            stdout=subprocess.PIPE,
        )
        seen = child.stdout.read().split()
        _, status, usage = os.wait4(child.pid, 0)
    took = time.monotonic() - began
    size = os.path.getsize(path)
    verdict = "ok" if seen and seen[0].decode() == expected else "MISMATCH"
    print(
        f"bytes={size} seconds={took:.2f} MiB/s={size / took / 2**20:.1f} "
        f"Mbit/s={size * 8 / took / 1e6:.0f} cpu_user={usage.ru_utime:.2f}s "
        f"cpu_sys={usage.ru_stime:.2f}s status={os.waitstatus_to_exitcode(status)} "
        f"sha256={verdict}"
    )
    return verdict == "ok" and status == 0


def latency(binary, instance, samples, argv):
    first, done = [], []
    for _ in range(samples):
        began = time.monotonic()
        child = subprocess.Popen(
            [binary, "exec", instance, *argv], stdout=subprocess.PIPE, bufsize=0
        )
        if not child.stdout.read(1):
            print("no output", file=sys.stderr)
            return False
        first.append((time.monotonic() - began) * 1000)
        child.stdout.read()
        if child.wait() != 0:
            return False
        done.append((time.monotonic() - began) * 1000)
    spread("first byte", first)
    spread("exit", done)
    return True


def read_until(fd, wanted, limit):
    seen = b""
    until = time.monotonic() + limit
    while wanted not in seen:
        left = until - time.monotonic()
        if left <= 0 or not select.select([fd], [], [], left)[0]:
            raise TimeoutError(seen)
        seen += os.read(fd, 4096)
    return seen


def echo(binary, instance, samples):
    pid, fd = pty.fork()
    if pid == 0:
        os.execv(binary, [binary, "pty", instance, "cat"])
    time.sleep(3)
    times = []
    for index in range(samples):
        key = bytes([ord("a") + index % 26])
        while select.select([fd], [], [], 0.3)[0]:
            os.read(fd, 4096)
        began = time.monotonic()
        os.write(fd, key)
        read_until(fd, key, 10)
        times.append((time.monotonic() - began) * 1000)
    os.write(fd, b"\n\x04")
    os.waitpid(pid, 0)
    spread("echo", times)
    return True


def lines(binary, instance, samples):
    child = subprocess.Popen(
        [binary, "exec", instance, "/usr/bin/cat"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        bufsize=0,
    )
    times = []
    for index in range(samples + 1):
        line = f"line {index}\n".encode()
        began = time.monotonic()
        child.stdin.write(line)
        read_until(child.stdout.fileno(), line, 30)
        # The first line also waits for the session and the program to start.
        if index:
            times.append((time.monotonic() - began) * 1000)
        time.sleep(0.05)
    child.stdin.close()
    child.wait()
    spread("line", times)
    return child.returncode == 0


def main():
    mode, binary, instance, *rest = sys.argv[1:]
    split = rest.index("--") if "--" in rest else len(rest)
    options, argv = rest[:split], rest[split + 1 :]
    if mode == "throughput":
        ok = throughput(binary, instance, options[0], options[1], argv)
    elif mode == "upload":
        ok = upload(binary, instance, options[0], options[1])
    elif mode == "latency":
        ok = latency(binary, instance, int(options[0]), argv)
    elif mode == "echo":
        ok = echo(binary, instance, int(options[0]))
    elif mode == "lines":
        ok = lines(binary, instance, int(options[0]))
    else:
        raise SystemExit(__doc__)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
