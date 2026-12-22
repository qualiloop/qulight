"""Test an installed PyPI wheel and npm launcher together without touching a user server."""
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

import qulight


def main():
    if sys.prefix == sys.base_prefix:
        raise RuntimeError("Run this test with the wheel installed in a fresh virtual environment.")
    if not Path(qulight.__file__).resolve().is_relative_to(Path(sys.prefix).resolve()):
        raise RuntimeError("Expected the wheel's qulight module")
    launcher = Path(sys.argv[1]).resolve()
    executable = Path(sys.executable).parent / ("qulight.exe" if os.name == "nt" else "qulight")
    # Use the installed Node entry point directly, including on Windows.
    node = shutil.which("node")
    if not node or not launcher.is_file() or not executable.is_file():
        raise RuntimeError("Expected Node, the installed cli.cjs and the native wheel script")
    with tempfile.TemporaryDirectory() as directory, socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{sock.getsockname()[1]}"
        sock.close()
        url = "http://" + address
        env = {k: v for k, v in os.environ.items() if not k.startswith("QULIGHT_")}
        env["QULIGHT_ENDPOINT"] = url
        server = subprocess.Popen(
            [executable, "serve", "--data-dir", "store", "--http-listen", address,
             "--grpc-listen", "off", "--updates", "off"], cwd=directory, env=env,
        )
        try:
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError("Server exited during startup")
                try:
                    with urllib.request.urlopen(url + "/health", timeout=1) as result:
                        if result.status == 200:
                            break
                except OSError:
                    time.sleep(0.1)
            else:
                raise TimeoutError("Server did not start")
            assert qulight.init(service_name="registry-smoke", endpoint=url, providers=())
            with qulight.span("example.turn") as turn:
                with qulight.span("example.lookup"):
                    pass
            assert qulight.flush(), qulight.stats()
            cli = [node, launcher]
            for _ in range(40):
                result = subprocess.check_output(
                    [*cli, "traces", "list", "--service", "registry-smoke", "--json"],
                    cwd=directory, env=env, timeout=10,
                )
                if turn.trace_id.encode() in result:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("npm CLI did not find the Python trace")
            invalid = subprocess.run([*cli, "--unknown-option"], cwd=directory, env=env,
                                     stderr=subprocess.PIPE, timeout=10)
            assert invalid.returncode == 2, invalid.returncode
            print("Found the Python trace through the npm CLI. Exit codes preserved.")
        finally:
            qulight.shutdown()
            if server.poll() is None:
                server.terminate()
            server.wait(timeout=10)


if __name__ == "__main__":
    main()
