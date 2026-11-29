import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Gtk from 'gi://Gtk?version=4.0';
import {playFrom} from '../desktop/media.mjs';

Gtk.init();
const loop = new GLib.MainLoop(null, false);
let passed = false;
const media = playFrom(Gio.File.new_for_path(ARGV[0]).get_uri(), 1250, error => {
    printerr(error);
    loop.quit();
});
GLib.timeout_add(GLib.PRIORITY_DEFAULT, 30, () => {
    const position = media.get_timestamp();
    if (position >= 1250000 && position < 3000000 && !media.is_seeking()) {
        print(`GTK playback positioned at ${Math.floor(position / 1000)} ms`);
        passed = true;
        loop.quit();
        return GLib.SOURCE_REMOVE;
    }
    return GLib.SOURCE_CONTINUE;
});
GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 8, () => {
    loop.quit();
    return GLib.SOURCE_REMOVE;
});
loop.run();
if (!passed)
    throw new Error('GTK playback did not seek to the requested timestamp');
