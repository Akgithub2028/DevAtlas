"""Smoke-test local MCP discovery in Codex and Claude Code without an API prompt."""
import argparse
import json
import os
import selectors
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from atlas_harness import Atlas


def call_codex(atlas, grant, root, project):
    codex = shutil.which("codex")
    if not codex:
        raise RuntimeError("Codex CLI is unavailable")
    settings = {"command":str(atlas.bin_dir / "devatlas"),
                "args":["mcp","serve","--grant",grant]}
    environment = ",".join(f"{key}={json.dumps(atlas.env[key])}"
                           for key in atlas.env if key.startswith("XDG_") and key.endswith("_DIR")
                           or key in ("XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"))
    config = 'mcp_servers={devatlas={command=' + json.dumps(settings["command"]) + (
        ',args=' + json.dumps(settings["args"]) + ',env={' + environment + '}}}')
    with tempfile.TemporaryFile() as errors:
        process = subprocess.Popen([codex, "-c", config, "app-server", "--stdio"],
                                   cwd=project, env=atlas.env | {"OTEL_SDK_DISABLED":"true"},
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=errors, bufsize=0)
        buffered = bytearray()
        selector = selectors.DefaultSelector()
        selector.register(process.stdout, selectors.EVENT_READ)

        def send(id, method, params):
            msg = {"method":method,"params":params}
            if id is not None:
                msg["id"] = id
            process.stdin.write((json.dumps(msg) + "\n").encode())

        def receive(id):
            end = time.monotonic() + 45
            while time.monotonic() < end:
                while b"\n" in buffered:
                    raw, _, remainder = buffered.partition(b"\n")
                    buffered[:] = remainder
                    message = json.loads(raw)
                    if message.get("id") == id:
                        assert "error" not in message, message
                        return message["result"]
                if selector.select(0.5):
                    data = os.read(process.stdout.fileno(), 65536)
                    if not data:
                        errors.seek(0)
                        raise RuntimeError(errors.read().decode())
                    buffered.extend(data)
            raise TimeoutError(f"Codex MCP response {id} timed out")

        try:
            send(1, "initialize", {"clientInfo":{"name":"devatlas_acceptance","version":"1"}})
            receive(1)
            send(None, "initialized", {})
            send(2, "mcpServerStatus/list", {"serverName":"devatlas"})
            status = receive(2)
            server = next(item for item in status["data"] if item["name"] == "devatlas")
            assert "search_project" in server["tools"], server
            send(3, "thread/start", {"cwd":str(project),"approvalPolicy":"never","sandbox":"read-only"})
            thread = receive(3)["thread"]["id"]
            send(4, "mcpServer/tool/call", {"threadId":thread,"server":"devatlas","tool":"search_project",
                                           "arguments":{"query":"offlineprobe","root_id":root}})
            result = receive(4)
            assert "source.py" in json.dumps(result), result
            print("Codex discovered and called the local MCP tool")
        finally:
            selector.close()
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            process.stdin.close()
            process.stdout.close()


def call_claude(atlas, grant, project):
    claude = shutil.which("claude")
    if not claude:
        raise RuntimeError("Claude Code is unavailable")
    config = atlas.directory / "claude-config"
    config.mkdir()
    environment = atlas.env | {"CLAUDE_CONFIG_DIR":str(config), "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1"}
    forwarded = {key: atlas.env[key] for key in (
        "XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME")}
    config_json = {"type":"stdio","command":str(atlas.bin_dir / "devatlas"),
                   "args":["mcp","serve","--grant",grant],"env":forwarded}
    result = subprocess.run([claude, "mcp", "add-json", "--scope", "local", "devatlas",
                             json.dumps(config_json)], cwd=project, env=environment,
                            capture_output=True, text=True, timeout=20)
    assert result.returncode == 0, result.stderr
    result = subprocess.run([claude, "mcp", "get", "devatlas"], cwd=project, env=environment,
                            capture_output=True, text=True, check=True, timeout=40)
    assert "connected" in result.stdout.lower(), result.stdout
    print("Claude Code health check connected to the local stdio server")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--client", choices=("codex","claude","both"), default="both")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-clients-") as directory:
        base = Path(directory)
        project = base / "project"
        project.mkdir()
        (project / "source.py").write_text("def offlineprobe():\n    return True\n")
        with Atlas(base / "atlas", args.bin_dir, False) as atlas:
            root = atlas.add(project)
            atlas.wait(root)
            grant = atlas.json("mcp", "grant", "create", root, "10", "200")["id"]
            if args.client in ("codex","both"):
                call_codex(atlas, grant, root, project)
            if args.client in ("claude","both"):
                call_claude(atlas, grant, project)


if __name__ == "__main__":
    main()
