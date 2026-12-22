# Linux performance comparison

`bench.py` compares two `cua-driver` binaries call by call in a private desktop. It
starts its own D-Bus session, accessibility bus and display and never uses the real ones.
The window under test is generated (`fixture_gtk3.py`, fixed seed). Only `list_apps` reads
something real: `/proc` and the installed `.desktop` files.

```sh
cd libs/cua-driver/rust/scripts/linux-perf
nix-shell shell.nix --run "python3 bench.py --base OLD/cua-driver --head NEW/cua-driver"
nix-shell shell.nix --run "python3 bench.py --session hyprland --outputs 3 \
  --base OLD/cua-driver --head NEW/cua-driver"
```

Build both binaries the same way (`cargo build --release -p cua-driver`) and measure on an
idle machine: load slows the driver that wakes other processes more often, so it changes the
ratio and not only the times. The load average is part of the output.

For each case the two drivers take turns, and the one that goes first changes every round.
A refused call ends the run. Output for each driver:

- median and p95 of the wall time of one tool call, and the time of its first call, which
  is not part of them. The driver that makes the very first call also pays for what the
  application and the display build for it, so compare it only with a second run that has
  `--swap`,
- CPU time and page faults of the driver process for one call, helper programs included, the
  application and the bus not. CPU time is counted in steps of 10 ms,
- the D-Bus method calls of one read, counted with `dbus-monitor` in a separate call. A
  driver that reads ahead asks some nodes twice when the application is slow,
- the size of the returned PNG,
- how many clicks, text changes and key presses reached the window in all rounds.

`different: 0/20` says that in all 20 rounds both answers were equal except for ids, clocks
and wall times, and the window received the same input. Pictures are compared by format and
pixels. `--dump DIR` writes the first answers that differ, else the last ones.

| Case | Call |
| --- | --- |
| `tree`, `tree_full`, `tree_query` | `get_window_state` without a screenshot |
| `tree_blind` | the same for an application without accessibility, once the driver knows it: after two reads at least 5 s apart. One read a minute still makes all tries |
| `shot`, `tree_shot` | screenshot only, tree and screenshot |
| `desktop` | `get_desktop_state` |
| `click_token`, `click_pixel`, `click_foreground`, `invoke_menu`, `press_key`, `type_foreground`, `type_long` (300 characters), `type_text`, `set_value` | one action after a fresh read, only the action is timed |
| `list_windows`, `list_apps` | the listings |

The nested Hyprland has no mouse, so its window first learns of a pointer from the click
itself and no button reacts to `click_foreground`: 0 events for both drivers.

`--app COMMAND` measures another program's window, for example `--app "chromium page.html"`.
Hyprland has no headless mode, so it runs nested in a virtual KWin. `--scaled-outputs` gives
its second and third monitor a scale.
