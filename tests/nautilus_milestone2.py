"""Exercise the Nautilus 46 menu adapter with a stopped daemon."""
import importlib.util
from pathlib import Path
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location("devatlas_nautilus", Path(__file__).parents[1] / "desktop/nautilus/devatlas.py")
adapter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(adapter)

calls = []
real_gio = adapter.Gio
adapter.Gio = SimpleNamespace(
    File=real_gio.File,
    SubprocessFlags=real_gio.SubprocessFlags,
    Subprocess=SimpleNamespace(new=lambda argv, _flags: calls.append(argv)),
)

def file(uri, directory=False):
    return SimpleNamespace(get_uri=lambda: uri, is_directory=lambda: directory)

provider = adapter.DevAtlasMenu()
assert provider.get_file_items([file("sftp://example.org/file")]) == []
assert provider.get_file_items([file("file:///tmp/one"), file("file:///tmp/two")]) == []
workspace, = provider.get_background_items(file("file:///tmp/source%20tree", True))
workspace.emit("activate")
source, lineage = provider.get_file_items([file("file:///tmp/source%20tree/README.md")])
source.emit("activate")
lineage.emit("activate")
assert calls == [
    ["/usr/bin/devatlas", "open-search", "--workspace", "/tmp/source tree"],
    ["/usr/bin/devatlas", "open-search", "--inspect", "/tmp/source tree/README.md"],
    ["/usr/bin/devatlas", "open-search", "--lineage", "/tmp/source tree/README.md"],
]
print("Verified Nautilus 46 action dispatch without the daemon and native URI scope.")
