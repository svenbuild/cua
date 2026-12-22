#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Compare two Windows cua-driver builds, call by call, with no window.

    python3 daemon_bench.py BEFORE.exe AFTER.exe [--runs 20] [--json out.json]

Each build gets its own daemon on a random pipe name, with a temporary home,
no cursor overlay and no console window. The user's own daemon, settings and
apps are not touched. Each turn runs every case once with both builds, which
swap places from turn to turn, so load from other programs and warm system
caches favour neither. One turn runs first and is not counted. The tools called
only read; none sends input.

  cli:NAME      wall time of one `cua-driver call NAME` process, or of the
                named command, telemetry on, as after a default installation
  cli-off:NAME  the same with telemetry off
  daemon:NAME   the same tool over one open pipe, without process start, from
                the second call on
  fresh:NAME    the first call of a new daemon, over an open pipe

Nothing is sent anywhere: a proxy in this script takes every telemetry request,
waits as long as a real one takes (--network-ms) and closes the connection.

Replies of both builds are compared after dropping fields that change between
any two calls (ids, times). A mismatch ends the run with exit code 1.
"""
import argparse
import ctypes
import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from ctypes import wintypes

NO_WINDOW = 0x08000000
CLI_TOOLS = ["get_screen_size", "describe"]
COMMANDS = {"describe": ["describe", "click"]}
FRESH_TOOLS = ["list_apps"]
DAEMON_TOOLS = ["get_screen_size", "list_windows", "check_permissions", "list_apps"]
user32 = ctypes.WinDLL("user32", use_last_error=True)


def windows_of(pid):
    """Every top-level window, shown or not, that `pid` owns."""
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(hwnd, _):
        owner = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid:
            found.append(hwnd)
        return True

    user32.EnumWindows(visit, 0)
    return found


def start_proxy(network_ms):
    """A local stand-in for the network; returns its URL."""
    server = socket.create_server(("127.0.0.1", 0))

    def answer(client):
        time.sleep(network_ms / 1e3)
        client.close()

    def accept():
        while True:
            client, _ = server.accept()
            threading.Thread(target=answer, args=(client,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return f"http://127.0.0.1:{server.getsockname()[1]}"


class Build:
    def __init__(self, name, exe, home, proxy):
        self.name, self.exe = name, str(pathlib.Path(exe).resolve())
        self.home, self.proxy = home, proxy
        self.pipe = rf"\\.\pipe\cua-perf-{uuid.uuid4().hex}"
        root = pathlib.Path(home, uuid.uuid4().hex)
        self.env = {k: v for k, v in os.environ.items() if not k.upper().startswith("CUA_")}
        for key in ("HOME", "USERPROFILE", "LOCALAPPDATA", "CUA_HOME", "CUA_DRIVER_RS_HOME",
                    "CUA_DRIVER_TELEMETRY_HOME"):
            path = root / key.lower()
            path.mkdir(parents=True)
            self.env[key] = str(path)
        self.env.update(DO_NOT_TRACK="1", CUA_DRIVER_RS_UPDATE_CHECK="0",
                        HTTPS_PROXY=proxy, HTTP_PROXY=proxy, ALL_PROXY=proxy)
        # An installation that has registered already, as after any first run.
        telemetry = root / "cua_driver_telemetry_home"
        (telemetry / ".installation_recorded").write_text("1")
        (telemetry / ".release_installed").mkdir()
        version = self.run("--version").split()[-1]
        (telemetry / ".release_installed" / version).write_text("1")
        self.tracked = {k: v for k, v in self.env.items() if k != "DO_NOT_TRACK"}
        self.log = open(root / "daemon.log", "wb")
        self.daemon = subprocess.Popen(
            [self.exe, "serve", "--no-overlay", "--socket", self.pipe], env=self.tracked,
            stdin=subprocess.DEVNULL, stdout=self.log, stderr=self.log, creationflags=NO_WINDOW)
        deadline = time.time() + 20
        while True:
            try:
                self.stream = open(self.pipe, "r+b", buffering=0)
                break
            except OSError:
                if time.time() > deadline or self.daemon.poll() is not None:
                    raise SystemExit(f"{name}: daemon did not start, see {self.log.name}")
                time.sleep(0.05)

    def run(self, *args, env=None):
        done = subprocess.run([self.exe, *args], env=env or self.env, stdin=subprocess.DEVNULL,
                              capture_output=True, creationflags=NO_WINDOW, timeout=60)
        if done.returncode:
            raise SystemExit(f"{self.name} {args}: exit {done.returncode}\n{done.stderr.decode()}")
        return done.stdout.decode()

    def request(self, **request):
        self.stream.write(json.dumps(request).encode() + b"\n")
        reply = bytearray()
        while not reply.endswith(b"\n"):
            chunk = self.stream.read(1 << 20)
            if not chunk:
                raise SystemExit(f"{self.name}: daemon closed the pipe")
            reply += chunk
        return json.loads(reply)

    def fresh(self, case):
        """`case` as the first call of a new daemon of this build."""
        build = Build(self.name, self.exe, self.home, self.proxy)
        try:
            return build.measure(case)
        finally:
            build.stop()

    def measure(self, case):
        kind, tool = case.split(":")
        start = time.perf_counter()
        if kind in ("daemon", "fresh"):
            reply = self.request(method="call", name=tool, args={})
            elapsed = time.perf_counter() - start
            if not reply["ok"]:
                raise SystemExit(f"{self.name} {case}: {reply}")
            reply = reply["result"]
        else:
            env = self.tracked if kind == "cli" else self.env
            command = COMMANDS.get(tool) or ["call", tool, "--socket", self.pipe]
            reply = self.run(*command, env=env)
            elapsed = time.perf_counter() - start
        return elapsed * 1e3, comparable(reply)

    def stop(self):
        try:
            self.request(method="shutdown")
            self.daemon.wait(10)
        except (OSError, SystemExit, subprocess.TimeoutExpired):
            self.daemon.kill()
        self.stream.close()
        self.log.close()


def comparable(value):
    """Drop what differs between any two calls, whatever the build."""
    if isinstance(value, dict):
        return {k: comparable(v) for k, v in value.items()
                if k not in ("snapshot_id", "capture_id", "session_id", "_meta")}
    return [comparable(v) for v in value] if isinstance(value, list) else value


def quantile(samples, q):
    samples = sorted(samples)
    return samples[round((len(samples) - 1) * q)]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("before")
    parser.add_argument("after")
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--only", help="run the cases whose name contains this")
    parser.add_argument("--network-ms", type=float, default=65,
                        help="how long a telemetry request takes (default 65)")
    parser.add_argument("--json", help="also write the samples here")
    options = parser.parse_args()
    cases = [f"{kind}:{tool}" for kind, tools in
             (("cli", CLI_TOOLS), ("cli-off", CLI_TOOLS), ("fresh", FRESH_TOOLS),
              ("daemon", DAEMON_TOOLS)) for tool in tools]
    cases = [case for case in cases if not options.only or options.only in case]
    samples = {case: ([], []) for case in cases}
    mismatches = []
    with tempfile.TemporaryDirectory(prefix="cua-perf-", ignore_cleanup_errors=True) as home:
        proxy = start_proxy(options.network_ms)
        builds = [Build(name, exe, home, proxy)
                  for name, exe in (("before", options.before), ("after", options.after))]
        try:
            for turn in range(options.runs + 1):
                for case in cases:
                    replies = [None, None]
                    for index in (0, 1) if turn % 2 else (1, 0):
                        build = builds[index]
                        run = build.fresh if case.startswith("fresh:") else build.measure
                        elapsed, replies[index] = run(case)
                        if turn:
                            samples[case][index].append(elapsed)
                    if replies[0] != replies[1]:
                        mismatches.append(f"{case} in turn {turn}")
            owned = {build.name: len(windows_of(build.daemon.pid)) for build in builds}
        finally:
            for build in builds:
                build.stop()
    print(f"{options.runs} counted turns; milliseconds; {options.network_ms:g} ms per telemetry request")
    print(f"{'case':<26} {'median before':>14} {'after':>8}   {'p95 before':>10} {'after':>8}   less")
    for case, (before, after) in samples.items():
        saved = 100 * (1 - quantile(after, .5) / quantile(before, .5))
        print(f"{case:<26} {quantile(before, .5):14.1f} {quantile(after, .5):8.1f}   "
              f"{quantile(before, .95):10.1f} {quantile(after, .95):8.1f}   {saved:.1f} %")
    print(f"windows owned by the daemons: {owned}; replies that differ: {mismatches or 'none'}")
    if options.json:
        pathlib.Path(options.json).write_text(json.dumps(samples, indent=1))
    return 1 if mismatches else 0


if __name__ == "__main__":
    sys.exit(main())
