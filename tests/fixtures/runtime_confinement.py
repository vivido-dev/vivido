"""Check two disposable Unix Vivido automation endpoints and their independent lifetimes."""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time


def main():
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="v04-", dir="/tmp") as tmp:
        base = Path(tmp)
        # Permit traversal up to Vivido's own private directory during the foreign-UID check.
        base.chmod(0o711)
        env = os.environ.copy()
        env.update(XDG_RUNTIME_DIR=tmp, XDG_STATE_HOME=tmp, XDG_CONFIG_HOME=tmp, HOME=tmp)
        for key in ("VIVIDO_SOCKET", "VIVIDO_SESSION"):
            env.pop(key, None)
        root = base / "vivido"
        handles = []
        endpoints = []
        def call(name, *args, **kwargs):
            return subprocess.run([binary, "msg", "--target", name, *args], env=env,
                                  capture_output=True, timeout=5, **kwargs)
        try:
            for name in ("first", "peer"):
                host = subprocess.Popen([binary, "--headless", "--foreground", "--session", name,
                                         "-e", "/bin/cat"], env=env, umask=0,
                                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                handles.append(host)
                deadline = time.monotonic() + 20
                while call(name, "ping").returncode:
                    if host.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(f"failed to start {name}")
                    time.sleep(.05)
                digest = hashlib.sha256(name.encode()).hexdigest()[:32]
                endpoint = root / f"session-{digest}.sock"
                endpoints.append(endpoint)
                assert stat.S_ISSOCK(endpoint.stat().st_mode)
                assert stat.S_IMODE(root.stat().st_mode) == 0o700
                assert stat.S_IMODE(endpoint.stat().st_mode) == 0o600
            windows = [json.loads(call(name, "list-windows", check=True).stdout)["windows"][0] for name in ("first", "peer")]
            assert windows[0]["window_id"] == windows[1]["window_id"], windows
            if sys.platform == "linux" and os.geteuid() == 0:
                identity = dict(user=65534, group=65534, extra_groups=[])
                result = call("peer", "ping", **identity)
                assert result.returncode != 0
                direct = subprocess.run([binary, "msg", "--socket", endpoints[1], "ping"],
                                        env=env, capture_output=True, timeout=5, **identity)
                assert direct.returncode != 0, "foreign UID connected by explicit socket path"
                assert b"PermissionDenied" in direct.stderr, direct.stderr
                print("Linux foreign-UID discovery and explicit socket connection refused")
            call("first", "quit", check=True)
            handles[0].wait(timeout=10)
            assert not endpoints[0].exists() and endpoints[1].is_socket()
            call("peer", "ping", check=True)
            call("peer", "quit", check=True)
            handles[1].wait(timeout=10)
            assert not endpoints[1].exists()
            print(f"two authenticated peers reused window {windows[0]['window_id']}; 0700 directory, 0600 sockets, isolated cleanup")
        finally:
            for host in handles:
                if host.poll() is None:
                    host.terminate()
                    host.wait(timeout=5)


if __name__ == "__main__":
    main()
