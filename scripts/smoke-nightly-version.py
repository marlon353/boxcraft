#!/usr/bin/env python3
"""Check an already built CLI and server against their expected package version."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    if len(sys.argv) != 4:
        raise SystemExit(f"usage: {sys.argv[0]} CLI SERVER VERSION")
    cli, server = (str(Path(path).resolve()) for path in sys.argv[1:3])
    version = sys.argv[3]
    with tempfile.TemporaryDirectory(prefix="boxcraft-version-") as temp:
        root = Path(temp)
        env = {**os.environ, "BOXCRAFT_CONFIG_DIR": str(root / "preferences")}
        library = [cli, "--library", str(root / "library.json")]

        def run(*args, stdin=None):
            return subprocess.run(
                args, input=stdin, capture_output=True, text=True, env=env, check=True, timeout=30
            ).stdout

        bundle = json.loads(run(*library, "support-bundle", "--dry-run"))
        install = next(file["text"] for file in bundle["files"] if file["name"] == "installation.json")
        initialize = json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "version-smoke", "version": "1"}},
        }) + "\n"
        mcp = json.loads(run(*library, "mcp", "--automation-read-root", temp,
                             "--automation-write-root", temp, stdin=initialize))
        answers = {
            "CLI --version": run(cli, "--version").strip().removeprefix("boxcraft-cli "),
            "server --version": run(server, "--version").strip().removeprefix("boxcraft-server "),
            "support bundle": json.loads(install)["boxcraft"],
            "MCP serverInfo": mcp["result"]["serverInfo"]["version"],
        }
        failures = [f"{name}: expected {version}, got {actual}" for name, actual in answers.items() if actual != version]
        if failures:
            raise SystemExit("\n".join(failures))
        print(f"All four version surfaces report {version}")


if __name__ == "__main__":
    main()
