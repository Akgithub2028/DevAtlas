"""Measure cold and warm local Code restoration together with fresh tmux panes."""
import argparse
import contextlib
import json
import os
import selectors
import subprocess
import tempfile
import time
from pathlib import Path
from zipfile import ZipFile

from atlas_harness import Atlas, eventually


def run(*args, **kwargs):
    return subprocess.run(args, text=True, capture_output=True, check=True, timeout=30, **kwargs)


@contextlib.contextmanager
def virtual_display(executable):
    with tempfile.TemporaryFile() as errors:
        display = subprocess.Popen(
            [executable, "-displayfd", "1", "-screen", "0", "1280x800x24",
             "-nolisten", "tcp", "-noreset"],
            stdout=subprocess.PIPE, stderr=errors,
        )
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(display.stdout, selectors.EVENT_READ)
                number = display.stdout.readline().strip() if selector.select(timeout=5) else b""
            if not number.isdigit():
                errors.seek(0)
                raise RuntimeError("Private X server failed: " + errors.read().decode(errors="replace"))
            yield ":" + number.decode()
        finally:
            if display.poll() is None:
                display.terminate()
            display.wait(timeout=5)
            display.stdout.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--tmux", type=Path, required=True)
    parser.add_argument("--xvfb", default="Xvfb")
    args = parser.parse_args()
    with (
        virtual_display(args.xvfb) as display,
        tempfile.TemporaryDirectory(prefix="atlas-editor-live-") as directory,
    ):
        base = Path(directory)
        project = base / "workspace"
        project.mkdir()
        for name in ["cold.py", "warm.py"]:
            (project / name).write_text("def benchmark_fixture():\n    return 1\n")
        git = ("/usr/bin/git", "-C", project)
        run(*git, "init", "-q")
        run(*git, "add", ".")
        run(*git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
            "commit", "-qm", "Local editor and tmux benchmark")
        tools = base / "tools"
        tools.mkdir()
        (tools / "tmux").symlink_to(args.tmux.resolve())
        (tools / "code").write_text("#!/bin/sh\n"
            'env -u ELECTRON_RUN_AS_NODE -u VSCODE_IPC_HOOK_CLI /usr/share/code/code '
            '--disable-gpu --ozone-platform=x11 --password-store=basic '
            '--no-sandbox --disable-crash-reporter '
            '--skip-welcome --skip-release-notes "$@" '
            '>>"$VSCODE_PORTABLE/launcher.log" 2>&1 &\n')
        (tools / "code").chmod(0o700)
        portable = base / "portable"
        extension = base / "monitor"
        extension.mkdir()
        (extension / "package.json").write_text(json.dumps({
            "name":"fixture-monitor","version":"1.0.0","publisher":"devatlas",
            "engines":{"vscode":"^1.90.0"},"main":"./main.js","activationEvents":["*"],
            "capabilities":{"untrustedWorkspaces":{"supported":True}},
        }))
        (extension / "main.js").write_text("""
const vscode = require('vscode');
const fs = require('node:fs');
const path = require('node:path');
exports.activate = context => {
    const fixture = process.env.DEVATLAS_TEST_EDITOR_ACK;
    const poll = () => {
        if (fs.existsSync(path.join(fixture, 'close'))) {
            clearInterval(timer);
            vscode.commands.executeCommand('workbench.action.quit');
            return;
        }
        const visible = vscode.window.visibleTextEditors;
        fs.writeFileSync(path.join(fixture, 'visible-' + process.pid + '.json'),
            JSON.stringify(visible.map(editor => ({
                name:path.basename(editor.document.fileName),
                line:editor.selection.active.line,
                column:editor.selection.active.character
            }))));
        for (const editor of visible) {
            const name = path.basename(editor.document.fileName);
            const ack = path.join(fixture, name + '.visible');
            if ((name === 'cold.py' || name === 'warm.py') && !fs.existsSync(ack) &&
                editor.selection.active.line === 1 && editor.selection.active.character === 4) {
                const pending = ack + '.' + process.pid;
                fs.writeFileSync(pending, JSON.stringify({
                    line:editor.selection.active.line, column:editor.selection.active.character,
                }));
                fs.renameSync(pending, ack);
            }
        }
    };
    const timer = setInterval(poll, 100);
    context.subscriptions.push({dispose:() => clearInterval(timer)});
    poll();
};
""".strip())
        profile = portable / "user-data"
        (profile / "User").mkdir(parents=True)
        (portable / "argv.json").write_text('{"disable-chromium-sandbox":true}')
        (profile / "User" / "settings.json").write_text(json.dumps({
            "telemetry.telemetryLevel":"off","update.mode":"none","extensions.autoUpdate":False,
            "extensions.autoCheckUpdates":False,"workbench.startupEditor":"none",
            "security.workspace.trust.enabled":True,"task.allowAutomaticTasks":"off",
        }))
        vsix = base / "monitor.vsix"
        with ZipFile(vsix,"w") as package:
            package.writestr("extension.vsixmanifest", """<?xml version="1.0"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <Metadata>
    <Identity Language="en-US" Id="fixture-monitor" Version="1.0.0" Publisher="devatlas" />
    <DisplayName>DevAtlas Benchmark Monitor</DisplayName>
    <Description>Local benchmark fixture</Description>
    <Properties><Property Id="Microsoft.VisualStudio.Code.Engine" Value="^1.90.0" /></Properties>
  </Metadata>
  <Installation><InstallationTarget Id="Microsoft.VisualStudio.Code" /></Installation>
  <Dependencies />
  <Assets><Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true" /></Assets>
</PackageManifest>
""")
            package.write(extension / "package.json", "extension/package.json")
            package.write(extension / "main.js", "extension/main.js")
        editor_env = {key:value for key,value in os.environ.items()
                      if key not in ("VSCODE_IPC_HOOK_CLI","WAYLAND_DISPLAY","XAUTHORITY")}
        editor_env.update(VSCODE_PORTABLE=str(portable), DISPLAY=display)
        run("/usr/bin/code","--install-extension",vsix,"--force",env=editor_env)
        acks = base / "acks"
        acks.mkdir()
        socket = base / "source"
        source = (args.tmux, "-S", socket, "-f", "/dev/null")
        run(*source, "new-session", "-d", "-s", "benchmark", "-c", project)
        run(*source, "split-window", "-d", "-t", "benchmark", "-c", project)
        atlas = Atlas(base / "atlas", args.bin_dir, False, **{
            "DEVATLAS_TEST_TOOL_DIR":str(tools),"DEVATLAS_TEST_EDITOR_ACK":str(acks),
            "VSCODE_PORTABLE":str(portable),"DISPLAY":display,
            "TMUX":f"{socket},1,0",
        }).start()
        for name in ("WAYLAND_DISPLAY","XAUTHORITY"):
            atlas.env.pop(name,None)
        tmux_created = []
        try:
            root = atlas.add(project)
            snapshot = atlas.json("workspace", "capture", root, "Live editor benchmark")
            tmux_saved = atlas.json("workspace", "attach-tmux", snapshot["id"], "benchmark")
            for name in ("cold.py","warm.py"):
                layout = {"schema":1,"tabs":[{"path":name,"group":1,"active":True,
                                             "dirty":False,"line":1,"column":4}]}
                out = run(atlas.bin_dir / "devatlas", "workspace", "attach-editor", tmux_saved["id"],
                          env=atlas.env, input=json.dumps(layout))
                saved = json.loads(out.stdout)
                plan = atlas.json("restore", "plan", saved["id"], "--editor", "--tmux")
                assert plan["plan"]["conflict"] is None, plan
                plan_id = plan["plan"]["id"]
                new_socket = Path(atlas.env["XDG_RUNTIME_DIR"]) / "devatlas" / f"tmux-{plan_id[:16]}"
                tmux_created.append(new_socket)
                started = time.monotonic()
                applied = atlas.json("restore", "apply", plan_id, "--approve", plan["hash"])
                assert applied["journal"]["editor"] == applied["journal"]["terminal"] == "success", applied
                observed = acks / f"{name}.visible"
                try:
                    eventually(observed.exists,timeout=12)
                except AssertionError:
                    launcher = portable / "launcher.log"
                    diagnostics = [launcher.read_text(errors="replace")[-1800:]] if launcher.exists() else []
                    diagnostics.extend(log.read_text() for log in acks.glob("visible-*.json"))
                    for log in sorted(profile.glob("logs/**/*.log"))[:10]:
                        diagnostics.append(f"{log.name}: {log.read_text(errors='replace')[-1200:]}")
                    raise AssertionError("Editor readiness was not reported\n" + "\n".join(diagnostics)) from None
                duration = time.monotonic() - started
                assert json.loads(observed.read_text()) == {"line":1,"column":4}
                panes = run(args.tmux, "-S", new_socket, "list-panes", "-t", "devatlas",
                            "-F", "#{pane_current_path}").stdout.splitlines()
                assert panes == [str(project)] * 2
                print(f"{name.removesuffix('.py').capitalize()} Git, visible editor file and two tmux panes took {duration:.3f} s")
        finally:
            (acks / "close").touch()
            for created in [socket,*tmux_created]:
                if created.exists():
                    run(args.tmux, "-S", created, "kill-server")
            atlas.stop()
            if (profile / "SingletonLock").is_symlink():
                eventually(lambda: not (profile / "SingletonLock").is_symlink(), timeout=12)


if __name__ == "__main__":
    main()
