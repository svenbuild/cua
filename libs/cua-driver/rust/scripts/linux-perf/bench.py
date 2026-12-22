#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Compare two cua-driver binaries on Linux in a private desktop.

    python3 bench.py --base OLD/cua-driver --head NEW/cua-driver [--session x11|hyprland]
                     [--runs 20] [--rows 40] [--cases tree,shot] [--json out.json]

Starts its own D-Bus session, accessibility bus, display (Xvfb, or a nested Hyprland)
and the generated GTK 3 window of fixture_gtk3.py. The real desktop is never used. Both
drivers run as `cua-driver mcp` against that same window and take turns, call by call, and
the driver that goes first changes every round. See README.md for the output.

Needs: dbus-run-session, dbus-monitor, at-spi2-core, python3 with gi and Pillow, GTK 3,
ImageMagick, grim, and Xvfb plus a window manager (openbox), or Hyprland plus kwin_wayland.
`nix-shell shell.nix` has everything but the two compositors.
"""
import argparse
import base64
import collections
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
CLEAN = ("DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE",
         "DBUS_SESSION_BUS_ADDRESS", "HYPRLAND_INSTANCE_SIGNATURE", "SWAYSOCK", "NIRI_SOCKET",
         "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_SESSION_ID", "HYPRLAND_CMD")


class Driver:
    """One `cua-driver mcp` process, spoken to over stdio."""

    def __init__(self, name, binary, env):
        home = tempfile.mkdtemp(prefix=f"cua-perf-{name}-", dir=env["HOME"])
        self.name, self.next_id = name, 0
        self.log = open(os.path.join(home, "stderr.log"), "w")
        self.process = subprocess.Popen(
            [binary, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log,
            env=dict(env, HOME=home, CUA_DRIVER_RS_TELEMETRY_ENABLED="false",
                     CUA_TELEMETRY_ENABLED="false", CUA_DRIVER_RS_UPDATE_CHECK="false"),
            start_new_session=True)
        self.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "perf", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message):
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        while True:
            line = self.process.stdout.readline()
            if not line:
                raise RuntimeError(f"{self.name} driver exited, see {self.log.name}")
            message = json.loads(line)
            if message.get("id") == self.next_id:
                return message

    def call(self, tool, arguments):
        started = time.perf_counter()
        reply = self.request("tools/call", {"name": tool, "arguments": arguments})
        elapsed = (time.perf_counter() - started) * 1000
        if "error" in reply:
            raise RuntimeError(f"{self.name} {tool}: {reply['error']}")
        if reply["result"].get("isError"):
            raise RuntimeError(f"{self.name} {tool} refused: {reply['result']['content']}")
        return elapsed, reply["result"]

    def work(self):
        """CPU time in ms and page faults so far, finished helper processes included."""
        with open(f"/proc/{self.process.pid}/stat") as stat:
            fields = stat.read().rsplit(")", 1)[1].split()
        ticks = sum(map(int, fields[11:15]))
        return ticks * 1000 / os.sysconf("SC_CLK_TCK"), int(fields[7]) + int(fields[8])

    def stop(self):
        self.process.stdin.close()
        try:
            self.process.wait(5)
        except subprocess.TimeoutExpired:
            self.process.kill()


def comparable(result):
    """The result without what differs between any two calls: ids, clocks and wall times.
    A picture counts by its format and pixels, not by how the PNG is compressed."""
    result = json.loads(json.dumps(result))
    for part in result["content"]:
        if part["type"] == "image":
            image = Image.open(io.BytesIO(base64.b64decode(part["data"])))
            digest = hashlib.sha256(image.tobytes()).hexdigest()
            part["data"] = f"{image.format} {image.mode} {image.size} {digest}"
    text = json.dumps(result, sort_keys=True)
    text = re.sub(r"\bs[0-9a-f]{8}\b", "SNAPSHOT", text)
    text = re.sub(r"walk_ms=\d+", "walk_ms=N", text)
    text = re.sub(r"(ui_tree_revision(?:=|\": ))\d+", r"\g<1>0", text)
    text = re.sub(r'"walk_elapsed_ms": \d+', '"walk_elapsed_ms": 0', text)
    return re.sub(r'"capture_id": "[^"]+"', '"capture_id": ""', text)


def bus_calls(address, pid, action):
    """The method calls of process `pid` on the accessibility bus while `action` runs, by member."""
    with tempfile.TemporaryFile("w+") as log:
        monitor = subprocess.Popen(
            ["stdbuf", "-oL", "dbus-monitor", "--address", address, "--profile"], stdout=log,
            stderr=subprocess.DEVNULL)
        time.sleep(0.3)
        action()
        time.sleep(0.3)
        monitor.terminate()
        monitor.wait()
        log.seek(0)
        calls = [line.rstrip("\n").split("\t") for line in log if line.startswith("mc\t")]
    calls = [call for call in calls if call[-1] not in ("BecomeMonitor", "Hello")]
    # Toolkits ask the registry now and then: count the driver's own calls only.
    own = {sender for sender in {call[3] for call in calls} if sender_pid(address, sender) == pid}
    return collections.Counter(call[-1] for call in calls if call[3] in own)


def sender_pid(address, sender):
    reply = subprocess.run(
        ["dbus-send", f"--bus={address}", "--print-reply=literal", "--dest=org.freedesktop.DBus",
         "/", "org.freedesktop.DBus.GetConnectionUnixProcessID", f"string:{sender}"],
        capture_output=True, text=True, check=False).stdout.split()
    return int(reply[-1]) if reply else None


def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, round(share * (len(ordered) - 1)))]


# The field `type_text` types into, emptied before every call.
TYPED = ("type_text", "text", 2)
SESSION_ONLY = {"click_pixel": "x11", "click_foreground": "hyprland", "press_key": "hyprland",
                "type_foreground": "hyprland", "type_long": "hyprland"}


def cases(window):
    """Name -> (tool, arguments of the untimed read before each call, arguments of the timed
    call given that read's answer)."""
    target = {"pid": window["pid"], "window_id": window["window_id"]}

    def read(tool, **arguments):
        return tool, None, lambda _state: arguments

    def act(tool, build, **state):
        return (tool, dict(target, full_output=True, **state),
                lambda state: dict(target, **build(state)))

    def element(state, role, position=0):
        found = [e for e in state["elements"] if e["role"] == role and e.get("frame")]
        return found[position]

    def token(state, role, position=0):
        return {"element_token": element(state, role, position)["element_token"]}

    def pixel(state, role, position=0):
        frame, bounds = element(state, role, position)["frame"], state["window_bounds"]
        scale = state["screenshot_width"] / bounds["width"]
        return {"x": (frame["x"] + frame["w"] / 2 - bounds["x"]) * scale,
                "y": (frame["y"] + frame["h"] / 2 - bounds["y"]) * scale}

    tree = {"include_screenshot": False}
    return {
        "tree": read("get_window_state", **target, **tree),
        "tree_full": read("get_window_state", **target, **tree, full_output=True),
        "tree_query": read("get_window_state", **target, **tree, query="tango"),
        "tree_blind": read("get_window_state", **target, **tree),
        "shot": read("get_window_state", **target, include_accessibility_tree=False),
        "tree_shot": read("get_window_state", **target),
        "desktop": read("get_desktop_state"),
        "list_windows": read("list_windows"),
        "list_apps": read("list_apps"),
        "click_token": act("click", lambda s: token(s, "button", 3), **tree),
        "click_pixel": act("click", lambda s: dict(
            pixel(s, "button", 3), capture_id=s["capture_id"])),
        "click_foreground": act("click", lambda s: dict(
            pixel(s, "button", 3), capture_id=s["capture_id"], delivery_mode="foreground")),
        "invoke_menu": act("invoke_menu", lambda s: {"path": ["Export", "Save all"]}, **tree),
        "press_key": act("press_key", lambda s: dict(
            key="Tab", delivery_mode="foreground"), **tree),
        "type_foreground": act("type_text", lambda s: dict(
            text="alpha", delivery_mode="foreground"), **tree),
        "type_long": act("type_text", lambda s: dict(
            text="alpha bravo " * 25, delivery_mode="foreground"), **tree),
        "type_text": act("type_text", lambda s: dict(token(s, TYPED[1], TYPED[2]), text="alpha"),
                         **tree),
        "set_value": act("set_value", lambda s: dict(token(s, "text", 1), value="bravo"), **tree),
    }


def wait_for(check, what, seconds=20):
    until = time.time() + seconds
    while time.time() < until:
        found = check()
        if found:
            return found
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {what}")


def start_display(options, env, started):
    size = options.size
    if options.session == "x11":
        read, write = os.pipe()
        started.append(subprocess.Popen(
            ["Xvfb", "-displayfd", str(write), "-screen", "0", f"{size}x24", "-nolisten", "tcp"],
            pass_fds=[write], env=env, stderr=subprocess.DEVNULL))
        os.close(write)
        env["DISPLAY"] = ":" + os.read(read, 16).decode().strip()
        env["GDK_BACKEND"] = "x11"
        started.append(subprocess.Popen(["openbox"], env=env, stderr=subprocess.DEVNULL))
        return
    # Hyprland has no headless mode of its own: nest it in a virtual KWin. The seat settings
    # make sure that it can never open the real screen when nesting fails.
    # Let the nested Hyprland, the only client, fill the virtual screen.
    settings = os.path.join(env["HOME"], ".config")
    os.makedirs(settings, exist_ok=True)
    with open(os.path.join(settings, "kwinrulesrc"), "w") as out:
        out.write("[1]\nDescription=fill\nmaximizehoriz=true\nmaximizehorizrule=2\n"
                  "maximizevert=true\nmaximizevertrule=2\nnoborder=true\nnoborderrule=2\n"
                  "[General]\ncount=1\nrules=1\n")
    log = open(os.path.join(env["HOME"], "compositors.log"), "w")
    started.append(subprocess.Popen(
        ["kwin_wayland", "--virtual", "--width", size.split("x")[0], "--height",
         size.split("x")[1], "--no-lockscreen", "--no-global-shortcuts", "--socket", "outer"],
        env=env, stdout=log, stderr=log))
    runtime = env["XDG_RUNTIME_DIR"]
    wait_for(lambda: os.path.exists(os.path.join(runtime, "outer")), "KWin")
    config = os.path.join(env["HOME"], "hyprland.lua")
    with open(config, "w") as out:
        out.write('hl.monitor({ output = "", mode = "preferred", position = "auto", scale = 1 })\n'
                  "hl.config({ animations = { enabled = false }, xwayland = { enabled = false },"
                  " misc = { disable_hyprland_logo = true, disable_watchdog_warning = true } })\n")
    started.append(subprocess.Popen(
        [os.environ.get("HYPRLAND_BIN", "Hyprland"), "--config", config], stdout=log, stderr=log,
        env=dict(env, WAYLAND_DISPLAY="outer", LIBSEAT_BACKEND="seatd",
                 SEATD_SOCK="/nonexistent")))
    instances = os.path.join(runtime, "hypr")
    env["HYPRLAND_INSTANCE_SIGNATURE"] = wait_for(
        lambda: os.path.isdir(instances) and next(iter(os.listdir(instances)), None), "Hyprland")
    env["WAYLAND_DISPLAY"] = wait_for(
        lambda: next((name for name in os.listdir(runtime)
                      if name.startswith("wayland-") and not name.endswith(".lock")), None),
        "the Hyprland display")
    env.update(GDK_BACKEND="wayland", XDG_CURRENT_DESKTOP="Hyprland",
               CUA_DRIVER_RS_ENABLE_WAYLAND="1", CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT="1")
    time.sleep(1)
    # The other monitors differ in size, and with --scaled-outputs in scale.
    for number in range(1, options.outputs):
        name, mode = f"PERF-{number}", ("1680x1050", "1920x1080")[(number - 1) % 2]
        scale = (1.25, 1.5)[(number - 1) % 2] if options.scaled_outputs else 1
        rule = f'output = "{name}", mode = "{mode}", position = "auto", scale = {scale}'
        for command in (["output", "create", "headless", name],
                        ["eval", f"hl.monitor({{ {rule} }})"]):
            subprocess.run(["hyprctl", *command], env=env, stdout=log, stderr=log, timeout=10,
                           check=True)
    time.sleep(1)


def open_window(command, env, started, driver, settle=1):
    """Start `command` and return its process and its window as the driver lists it."""
    process = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True,
                               stderr=subprocess.DEVNULL)
    started.append(process)

    def listed():
        windows = driver.call("list_windows", {})[1]["structuredContent"]["windows"]
        return next((w for w in windows if w["pid"] == process.pid), None)

    window = wait_for(listed, f"the window of {command[0]}")
    time.sleep(settle)
    return process, window


def received(env):
    with open(env["CUA_PERF_EVENTS"]) as events:
        return events.read().splitlines()


def settle(env, seen):
    """Wait until the application has acted on all input. A busy one may do so well after the
    driver's answer, and long text keeps it busy. `seen` events were there before the call."""
    until = time.time() + 0.5
    while time.time() < until:
        time.sleep(0.01)
        if len(received(env)) > seen:
            seen, until = len(received(env)), time.time() + 0.2


def measure(case, selected, drivers, address, env, options):
    """Take turns calling `case` on every driver. Returns the report row."""
    tool, before, build = selected

    def call(driver):
        state = driver.call("get_window_state", before)[1] if before else {}
        if case == TYPED[0]:
            field = [e for e in state["structuredContent"]["elements"] if e["role"] == TYPED[1]]
            driver.call("set_value", {"pid": before["pid"], "window_id": before["window_id"],
                                      "element_token": field[TYPED[2]]["element_token"],
                                      "value": ""})
            state = driver.call("get_window_state", before)[1]
        arguments = build(state.get("structuredContent"))
        cpu, faults = driver.work()
        elapsed, result = driver.call(tool, arguments)
        cpu_after, faults_after = driver.work()
        return elapsed, cpu_after - cpu, faults_after - faults, result

    first = {}
    for driver in reversed(drivers) if options.swap else drivers:
        before_call = len(received(env))
        first[driver.name] = call(driver)[0]
        if before:
            settle(env, before_call)
    if case == "tree_blind":
        # A window counts as one without a tree once it is still empty 5 s later.
        time.sleep(6)
        for driver in drivers:
            call(driver)
    samples = {driver.name: [] for driver in drivers}
    events = dict.fromkeys(samples, 0)
    different, load = 0, os.getloadavg()[0]
    for round_number in range(options.runs):
        answers = {}
        for driver in drivers if round_number % 2 == 0 else reversed(drivers):
            time.sleep(options.pause)
            before_call = len(received(env))
            samples[driver.name].append(call(driver))
            if before:
                settle(env, before_call)
            effects = received(env)[before_call:]
            events[driver.name] += len(effects)
            answers[driver.name] = comparable(samples[driver.name][-1][-1]) + repr(effects)
        mismatch = len(set(answers.values())) > 1
        if options.dump and (mismatch or not different):
            for name, answer in answers.items():
                path = os.path.join(options.dump, f"{case}-{name}")
                with open(path + ".json", "w") as out:
                    out.write(answer)
                for part in samples[name][-1][-1]["content"]:
                    if part["type"] == "image":
                        with open(path + ".png", "wb") as out:
                            out.write(base64.b64decode(part["data"]))
        different += mismatch
    row = {"rounds": options.runs, "rounds_with_different_results": different,
           "load_before": round(load, 2), "load_after": round(os.getloadavg()[0], 2)}
    for driver in drivers:
        times, cpus, faults, results = zip(*samples[driver.name])
        # An action's own calls cannot be told from those of the read before it.
        members = None if before else bus_calls(
            address, driver.process.pid, lambda: driver.call(tool, build(None)))
        images = [p["data"] for p in results[-1]["content"] if p["type"] == "image"]
        row[driver.name] = {
            "median_ms": round(statistics.median(times), 2),
            "p95_ms": round(percentile(times, 0.95), 2), "first_ms": round(first[driver.name], 2),
            "runs": len(times), "cpu_ms": round(sum(cpus) / len(cpus), 1),
            "page_faults": round(statistics.median(faults)), "events": events[driver.name],
            "dbus_calls": None if members is None else sum(members.values()),
            "dbus_members": members, "image_bytes": sum(len(i) * 3 // 4 for i in images),
            "result_bytes": len(json.dumps(results[-1]))}
    return row


def show(case, row, names):
    parts = []
    for name in names:
        r = row[name]
        calls = "D-Bus not counted" if r["dbus_calls"] is None else f"{r['dbus_calls']} D-Bus"
        parts.append(f"{name}: median {r['median_ms']} p95 {r['p95_ms']} first {r['first_ms']} ms, "
                     f"cpu {r['cpu_ms']} ms, {r['page_faults']} faults, {calls}, "
                     f"image {r['image_bytes'] // 1024} KB, {r['events']} events;")
    print(case, " ".join(parts), f"different: {row['rounds_with_different_results']}"
          f"/{row['rounds']}, load {row['load_before']}-{row['load_after']}", flush=True)


def run(options):
    # End like after an error: stop every process and remove the directory.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    env = dict(os.environ, CUA_PERF_EVENTS=os.path.join(os.environ["HOME"], "events"))
    open(env["CUA_PERF_EVENTS"], "w").close()
    started, drivers, report = [], [], {}
    generated = [sys.executable, os.path.join(HERE, "fixture_gtk3.py"), str(options.rows)]
    try:
        start_display(options, env, started)
        launcher = shutil.which("at-spi-bus-launcher") or os.path.join(
            os.environ.get("ATSPI_BIN", "/usr/libexec"), "at-spi-bus-launcher")
        started.append(subprocess.Popen([launcher, "--launch-immediately"], env=env,
                                        stderr=subprocess.DEVNULL))
        time.sleep(1)
        address = subprocess.run(
            ["dbus-send", "--session", "--print-reply=literal", "--dest=org.a11y.Bus",
             "/org/a11y/bus", "org.a11y.Bus.GetAddress"],
            env=env, capture_output=True, text=True, check=True).stdout.strip()
        for name in ("base", "head"):
            if getattr(options, name):
                drivers.append(Driver(name, os.path.abspath(getattr(options, name)), env))
        names = [driver.name for driver in drivers]
        process, window = open_window(shlex.split(options.app) or [*generated, "perf-fixture"],
                                      env, started, drivers[0], 4 if options.app else 1)
        wanted = options.cases.split(",") if options.cases else [
            case for case in cases(window) if SESSION_ONLY.get(case) in (None, options.session)]
        for case in sorted(wanted, key="tree_blind".__eq__):
            if case == "tree_blind":
                # Last and alone on the screen: a window of an application that stays off the
                # accessibility bus, and that is past its start.
                process.terminate()
                process, window = open_window(
                    [*generated, "perf-blind"], dict(env, NO_AT_BRIDGE="1"), started, drivers[0],
                    settle=16)
            report[case] = measure(case, cases(window)[case], drivers, address, env,
                                   options)
            show(case, report[case], names)
    finally:
        for driver in drivers:
            driver.stop()
        for process in reversed(started):
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(5)
            except subprocess.TimeoutExpired:
                process.kill()
        shutil.rmtree(env["HOME"], ignore_errors=True)
    if options.json:
        with open(options.json, "w") as out:
            json.dump(report, out, indent=1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base")
    parser.add_argument("--head")
    parser.add_argument("--session", choices=("x11", "hyprland"), default="x11")
    parser.add_argument("--size", default="1920x1080")
    parser.add_argument("--outputs", type=int, default=1, help="monitors (hyprland only)")
    parser.add_argument("--scaled-outputs", action="store_true",
                        help="scale the second and third monitor (hyprland only)")
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--rows", type=int, default=40)
    parser.add_argument("--app", default="", help="measure this command's window instead")
    parser.add_argument("--swap", action="store_true", help="let head make the first call")
    parser.add_argument("--pause", type=float, default=0.02)
    parser.add_argument("--cases", default="")
    parser.add_argument("--json")
    parser.add_argument("--dump")
    options = parser.parse_args()
    if os.environ.get("CUA_PERF_INNER") != "1":
        # Everything below, services the private bus starts included, sees only this directory.
        # The path stays short because Hyprland's socket path may hold 107 bytes.
        scratch = tempfile.mkdtemp(prefix="cp-", dir="/tmp")
        runtime = os.path.join(scratch, "r")
        os.mkdir(runtime, 0o700)
        env = {key: value for key, value in os.environ.items() if key not in CLEAN}
        env.update(
            CUA_PERF_INNER="1", HOME=scratch, QT_LINUX_ACCESSIBILITY_ALWAYS_ON="1",
            ACCESSIBILITY_ENABLED="1", XDG_RUNTIME_DIR=runtime, GTK_THEME="Adwaita",
            LC_ALL="C.UTF-8", GIO_USE_VFS="local",
            GSETTINGS_BACKEND="memory",
            # dbus-broker starts services through systemd, which a private bus lacks.
            ATSPI_DBUS_IMPLEMENTATION="dbus-daemon")
        os.execvpe("dbus-run-session", ["dbus-run-session", "--", sys.executable, *sys.argv], env)
    run(options)


if __name__ == "__main__":
    main()
