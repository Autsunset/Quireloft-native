"""Smoke-test the extracted native portable package on an X11 display."""

import argparse
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

from Xlib import X, Xatom
from Xlib.display import Display
from Xlib.error import BadWindow
from Xlib.protocol.event import ClientMessage


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path, help="Extracted Quireloft directory")
    package = parser.parse_args().package.resolve()
    executable = package / "quireloft-native"
    samples = [package / "验收样本" / name for name in ("物资清单.xlsx", "图文笔记.pdf")]
    for path in (executable, *samples):
        if not path.is_file():
            parser.error(f"Missing package file: {path}")

    display = Display()
    root = display.screen().root
    pid_atom = display.intern_atom("_NET_WM_PID")
    title_atom = display.intern_atom("_NET_WM_NAME")
    utf8 = display.intern_atom("UTF8_STRING")
    protocols = display.intern_atom("WM_PROTOCOLS")
    delete_window = display.intern_atom("WM_DELETE_WINDOW")

    with tempfile.TemporaryDirectory(prefix="quireloft-native-") as state:
        env = dict(os.environ, XDG_STATE_HOME=state, XDG_DATA_HOME=state, WAYLAND_DISPLAY="")
        primary = subprocess.Popen([executable, samples[0]], env=env)
        try:
            deadline = time.monotonic() + 30
            window = None
            while time.monotonic() < deadline and primary.poll() is None and window is None:
                for candidate in root.query_tree().children:
                    try:
                        pid = candidate.get_full_property(pid_atom, Xatom.CARDINAL)
                        if pid is None or list(pid.value) != [primary.pid]:
                            continue
                        title = candidate.get_full_property(title_atom, utf8)
                        if (title and b"Quireloft Native" in title.value
                                and candidate.get_attributes().map_state == X.IsViewable):
                            window = candidate
                            break
                    except BadWindow:
                        continue
                if window is None:
                    time.sleep(0.1)
            if window is None:
                raise RuntimeError(f"Native window did not open (exit status: {primary.poll()})")

            subprocess.run([executable, samples[1]], env=env, check=True, timeout=15)
            deadline = time.monotonic() + 30
            while primary.poll() is None and time.monotonic() < deadline:
                window.send_event(ClientMessage(
                    window=window, client_type=protocols,
                    data=(32, [delete_window, X.CurrentTime, 0, 0, 0]),
                ))
                display.flush()
                try:
                    primary.wait(timeout=0.25)
                except subprocess.TimeoutExpired:
                    continue
            if primary.poll() != 0:
                raise RuntimeError(f"Native window did not close normally (exit status: {primary.poll()})")

            session = json.loads((Path(state) / "quireloft/workspace.json").read_text(encoding="utf-8"))
            if {Path(tab["path"]) for tab in session["tabs"]} != set(samples):
                raise RuntimeError(f"Both sample tabs were not saved: {session['tabs']}")
            print("Native window opened, forwarded file, and saved both sample tabs.")
        finally:
            if primary.poll() is None:
                primary.kill()
            primary.wait()
            display.close()


if __name__ == "__main__":
    main()
