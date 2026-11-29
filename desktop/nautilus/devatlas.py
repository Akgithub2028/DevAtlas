"""Nautilus 4 actions. DevAtlas validates native paths against its catalog."""
import gi

gi.require_version("Nautilus", "4.0")
from gi.repository import Gio, GObject, Nautilus


class DevAtlasMenu(GObject.GObject, Nautilus.MenuProvider):
    @staticmethod
    def native_path(uri):
        file = Gio.File.new_for_uri(uri)
        return file.get_path() if file.is_native() else None

    def _item(self, name, label, mode, path):
        item = Nautilus.MenuItem(name=f"DevAtlas::{name}", label=label, tip="")
        item.connect("activate", lambda _item: Gio.Subprocess.new(
            ["/usr/bin/devatlas", "open-search", mode, path], Gio.SubprocessFlags.NONE
        ))
        return item

    def get_background_items(self, current_folder):
        path = self.native_path(current_folder.get_uri())
        return [self._item("SearchWorkspace", "Search this workspace", "--workspace", path)] if path else []

    def get_file_items(self, files):
        if len(files) != 1:
            return []
        info = files[0]
        path = self.native_path(info.get_uri())
        if not path:
            return []
        if info.is_directory():
            return [self._item("SearchFolder", "Search this workspace", "--workspace", path)]
        return [
            self._item("Inspect", "Inspect in DevAtlas", "--inspect", path),
            self._item("Lineage", "What produced this?", "--lineage", path),
        ]
