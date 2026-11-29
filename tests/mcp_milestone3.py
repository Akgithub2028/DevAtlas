"""Exercise the real DevAtlas stdio server over its pinned MCP protocol."""
import argparse
import json
import sqlite3
import subprocess
import tempfile
from pathlib import Path

from atlas_harness import Atlas


class Client:
    def __init__(self, atlas, grant):
        environment = atlas.env.copy()
        descriptors = ()
        if atlas.pipes:
            descriptors = (atlas.process.stdout.fileno(), atlas.process.stdin.fileno())
            environment["DEVATLAS_TEST_CLIENT_FDS"] = ",".join(map(str, descriptors))
        self.process = subprocess.Popen(
            [atlas.bin_dir / "devatlas", "mcp", "serve", "--grant", grant],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, env=environment, pass_fds=descriptors,
        )
        self.id = 0

    def send(self, method, params, notify=False):
        self.id += 1
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            message["id"] = self.id
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()
        if not notify:
            return json.loads(self.process.stdout.readline())

    def tool(self, name, **arguments):
        return self.send("tools/call", {"name": name, "arguments": arguments})

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=5)
        self.process.stdout.close()
        self.process.stderr.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--pipes", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="atlas-mcp-") as directory:
        base = Path(directory)
        a, b = base / "project_a", base / "project_b"
        for path in (a, b):
            path.mkdir()
        (a / "application.py").write_text("def calculate_cuda_blocks():\n    return 'continuity'\n")
        (a / ".env").write_text("continuity SYNTHETIC_OFF_SCOPE")
        (b / "foreign.py").write_text("continuity SYNTHETIC_CROSS_PROJECT")
        atlas = Atlas(base / "atlas", args.bin_dir, args.pipes).start()
        try:
            first, second = atlas.add(a, "first"), atlas.add(b, "second")
            atlas.wait(first)
            atlas.wait(second)
            grant = atlas.json("mcp", "grant", "create", first, "10", "120", "--lineage")["id"]
            client = Client(atlas, grant)
            try:
                result = client.send("initialize", {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "offline-acceptance", "version": "1"},
                })
                assert result["result"]["protocolVersion"] == "2025-11-25"
                client.send("notifications/initialized", {}, notify=True)
                names = {tool["name"] for tool in client.send("tools/list", {})["result"]["tools"]}
                assert names == {"search_project", "get_search_hit", "list_symbols", "get_artifact_lineage"}
                result = client.tool("search_project", query="continuity")
                data = result["result"]["structuredContent"]
                assert data["untrusted_project_data"]
                hits = data["data"]["hits"]
                assert hits and {hit["relative_path"] for hit in hits} == {"application.py"}, result
                assert len("".join(hit["excerpt"] for hit in hits).encode()) <= 120
                assert str(base) not in json.dumps(result) and "SYNTHETIC" not in json.dumps(result)
                hit = hits[0]["id"]
                assert client.tool("get_search_hit", hit_id=hit)["result"]["structuredContent"]
                assert client.tool("list_symbols", hit_id=hit)["result"]["structuredContent"]
                assert client.tool("get_artifact_lineage", hit_id=hit)["result"]["structuredContent"]
                for name, details in [
                    ("search_project", {"query":"continuity", "root_id":second}),
                    ("search_project", {"query":"continuity", "limit":21}),
                    ("search_project", {"query":"q" * 513}),
                    ("get_search_hit", {"hit_id":"invented"}),
                    ("get_search_hit", {"hit_id":hit, "path":"../../project_b/foreign.py"}),
                    ("capture", {}), ("shell", {}), ("apply_restore", {}), ("move_to_trash", {}),
                ]:
                    assert client.tool(name, **details)["result"]["isError"], (name, details)
                (a / "application.py").write_text("new revision")
                assert client.tool("get_search_hit", hit_id=hit)["result"]["isError"]
                atlas.run("mcp", "grant", "revoke", grant)
                assert client.tool("get_search_hit", hit_id=hit)["error"]["code"] == -32001
            finally:
                client.close()
            expired = atlas.json("mcp", "grant", "create", first, "1", "120")["id"]
            db_path = Path(atlas.env["XDG_DATA_HOME"]) / "devatlas" / "community.sqlite"
            with sqlite3.connect(db_path) as db:
                raw, = db.execute("SELECT body FROM records WHERE id=?", (expired,)).fetchone()
                db.execute("UPDATE records SET body=? WHERE id=?",
                           (json.dumps(json.loads(raw) | {"expires_utc_ms": 1}).encode(), expired))
            denied = atlas.run("mcp", "serve", "--grant", expired, check=False)
            assert denied.returncode != 0 and "expired" in denied.stderr
        finally:
            atlas.stop()


if __name__ == "__main__":
    main()
