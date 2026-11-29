import Gio from 'gi://Gio';
import Gtk from 'gi://Gtk?version=4.0';

export function playFrom(uri, offsetMs, onError) {
    const media = Gtk.MediaFile.new_for_file(Gio.File.new_for_uri(uri));
    const position = offsetMs * 1000;
    let started = false;
    const seek = () => {
        if (started || !media.is_prepared())
            return;
        started = true;
        if (position && !media.is_seekable()) {
            onError('This media stream cannot seek on this system.');
            return;
        }
        if (position)
            media.seek(position);
        media.play();
    };
    media.connect('notify::prepared', seek);
    media.connect('notify::error', () => onError(media.get_error()?.message || 'Media unavailable'));
    seek();
    return media;
}
