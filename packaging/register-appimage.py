"""Register a fixed AppImage for the current user's systemd and desktop session."""
import argparse
import os
from pathlib import Path
import re
import subprocess


def location(variable, default):
    return Path(os.environ.get(variable, Path.home() / default)).resolve()


def quote(path, field):
    text = str(path)
    if re.search(r"[\r\n\0]", text):
        raise ValueError("The AppImage path must be a single line.")
    text = text.replace("\\", "\\\\").replace('"', '\\"')
    if field == "desktop":
        text = text.replace("%", "%%").replace("$", "\\$").replace("`", "\\`")
        text = text.replace("\\", "\\\\")
    if field == "systemd":
        text = text.replace("%", "%%").replace("$", "$$")
    return '"' + text + '"'


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["install", "remove"])
    parser.add_argument("image", type=Path)
    parser.add_argument("appdir", type=Path)
    args = parser.parse_args()
    image = args.image.resolve()
    data = location("XDG_DATA_HOME", ".local/share")
    config = location("XDG_CONFIG_HOME", ".config")
    identifier = "io.github.devatlas.DevAtlas"
    share = args.appdir / "usr/share"
    service = args.appdir / "usr/lib/systemd/user/devatlas.service"
    extension = share / "nautilus-python/extensions/devatlas.py"
    provider_path = Path(f"gnome-shell/search-providers/{identifier}.search-provider.ini")
    provider = (share / provider_path).read_text()
    legacy_provider = data / provider_path
    launcher = quote(image, "desktop")
    dbus = quote(image, "dbus")
    systemd = quote(image, "systemd")
    files = {
        data / f"applications/{identifier}.desktop":
            (share / f"applications/{identifier}.desktop").read_text().replace(
                "Exec=/usr/lib/devatlas/devatlas-desktop", f"Exec={launcher}"
            ),
        data / "devatlas-desktop" / provider_path: provider,
        data / f"dbus-1/services/{identifier}.SearchProvider.service":
            (share / f"dbus-1/services/{identifier}.SearchProvider.service").read_text().replace(
                "/usr/lib/devatlas/devatlas-session-service", f"{dbus} --session-service"
            ),
        data / f"dbus-1/services/{identifier}.Host.service":
            (share / f"dbus-1/services/{identifier}.Host.service").read_text().replace(
                "/usr/lib/devatlas/devatlas-session-service", f"{dbus} --session-service"
            ),
        data / "nautilus-python/extensions/devatlas.py":
            extension.read_text().replace('"/usr/bin/devatlas",', f"{str(image)!r}, \"--cli\","),
        config / "systemd/user/devatlas.service":
            service.read_text().replace("/usr/bin/devatlasd --foreground", f"{systemd} --daemon --foreground"),
    }
    icon = data / f"icons/hicolor/scalable/apps/{identifier}.svg"
    files[icon] = (share / f"icons/hicolor/scalable/apps/{identifier}.svg").read_text()
    if args.action == "install":
        if not image.is_file() or not os.access(image, os.X_OK):
            raise SystemExit("Move the executable AppImage to its permanent location before registration.")
        for path, content in files.items():
            if path.exists() and path.read_text() != content:
                raise SystemExit(f"DevAtlas already has a different registration at {path}")
        for path, content in files.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            if not path.exists():
                with path.open("x") as file:
                    file.write(content)
    else:
        unit = config / "systemd/user/devatlas.service"
        if unit.is_file() and unit.read_text() == files[unit]:
            subprocess.run(["systemctl", "--user", "disable", "--now", "devatlas.service"], check=False)
        for path, content in files.items():
            if path.is_file() and path.read_text() == content:
                path.unlink()
    if legacy_provider.is_file() and legacy_provider.read_text() == provider:
        legacy_provider.unlink()
    subprocess.run(["systemctl", "--user", "daemon-reload"], check=False)


if __name__ == "__main__":
    main()
