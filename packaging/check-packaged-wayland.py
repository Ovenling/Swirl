"""Check the installed editor and daemon Wayland runtimes without a compositor."""

import ctypes
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile


def main():
    # The editor opens this library at window creation, so ldd cannot check it.
    try:
        egl = ctypes.CDLL("libwayland-egl.so.1")
        for operation in ("create", "destroy", "resize", "get_attached_size"):
            getattr(egl, f"wl_egl_window_{operation}")
    except (OSError, AttributeError) as error:
        raise SystemExit(f"Editor Wayland EGL runtime unavailable: {error}") from error

    with tempfile.TemporaryDirectory(prefix="swirl-wayland-check-") as directory:
        root = Path(directory)
        config = root / "config" / "ing.ovenl.swirl"
        (config / "menus").mkdir(parents=True)
        (config / "config.toml").write_text(
            'schemaVersion = 1\ndefaultMenu = "main"\nmenuOrder = ["main"]\n'
        )
        (config / "menus" / "main.toml").write_text(
            'id = "main"\nlabel = "Main"\n'
            '[[items]]\nid = "leaf"\nlabel = "Leaf"\n'
            '[items.action]\ntype = "exec"\nargv = ["true"]\n'
        )
        environment = os.environ.copy()
        for key in ["LD_LIBRARY_PATH", "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"]:
            environment.pop(key, None)
        environment.update(
            XDG_RUNTIME_DIR=directory,
            XDG_CONFIG_HOME=str(root / "config"),
            DBUS_SESSION_BUS_ADDRESS=f"unix:path={root / 'absent-bus'}",
        )
        # An inherited socket makes libwayland initialize. A nonexistent socket
        # path fails earlier and would miss the dlopen dependency entirely.
        client, peer = socket.socketpair()
        peer.close()
        with client:
            environment["WAYLAND_SOCKET"] = str(client.fileno())
            result = subprocess.run(
                [sys.argv[1]],
                env=environment,
                pass_fds=(client.fileno(),),
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
        # The deliberately closed peer must fail at protocol I/O, after loading
        # Wayland. Neither the user's compositor nor session bus is contacted.
        if result.returncode == 0 or "Broken pipe" not in result.stderr:
            raise SystemExit(
                f"Packaged Wayland startup failed before protocol I/O: {result.stderr}"
            )
        print("Packaged daemon loaded Wayland and reached protocol I/O.")


if __name__ == "__main__":
    main()
