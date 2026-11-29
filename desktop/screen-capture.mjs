import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

const PORTAL = 'org.freedesktop.portal.Desktop';
const BASE = '/org/freedesktop/portal/desktop';
const SCREEN = 'org.freedesktop.portal.ScreenCast';
const REQUEST = 'org.freedesktop.portal.Request';
const SESSION = 'org.freedesktop.portal.Session';
const GST = '/usr/bin/gst-launch-1.0';
const LIMIT = 2 * 1024 * 1024;

const variant = (signature, value) => new GLib.Variant(signature, value);
const token = () => `devatlas_${GLib.uuid_string_random().replaceAll('-', '_')}`;
const unpack = value => value instanceof GLib.Variant ? value.deepUnpack() : value;

function close(bus, handle, iface) {
    bus.call(PORTAL, handle, iface, 'Close', null, null, Gio.DBusCallFlags.NONE, 1500, null,
        (connection, result) => {
            try { connection.call_finish(result); } catch { /* The portal may have already closed it. */ }
        });
}

function request(bus, method, signature, positional, options, cancellable) {
    return new Promise((resolve, reject) => {
        const handleToken = token();
        const sender = bus.get_unique_name().slice(1).replaceAll('.', '_');
        const expected = `${BASE}/request/${sender}/${handleToken}`;
        let active = true;
        let subscription, cancelSignal;
        const finish = (error, value) => {
            if (!active)
                return;
            active = false;
            bus.signal_unsubscribe(subscription);
            cancellable.disconnect(cancelSignal);
            if (error)
                reject(error);
            else
                resolve(value);
        };
        subscription = bus.signal_subscribe(PORTAL, REQUEST, 'Response',
            expected, null, Gio.DBusSignalFlags.NONE, (_bus, _sender, _path, _iface, _member, response) => {
                const [status, result] = response.deepUnpack();
                finish(status ? new Error('Window sharing declined or cancelled') : null, result);
            });
        cancelSignal = cancellable.connect(() => {
            close(bus, expected, REQUEST);
            // Disconnect outside the cancellable callback to avoid waiting on itself.
            GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
                finish(new Error('Window sharing stopped'));
                return GLib.SOURCE_REMOVE;
            });
        });
        bus.call(PORTAL, BASE, SCREEN, method,
            variant(signature, [...positional, {...options, handle_token: variant('s', handleToken)}]),
            new GLib.VariantType('(o)'), Gio.DBusCallFlags.NONE, 8000, cancellable, (connection, receipt) => {
                try {
                    const [handle] = connection.call_finish(receipt).deepUnpack();
                    if (handle !== expected) {
                        close(bus, handle, REQUEST);
                        finish(new Error('This portal uses an unsupported request path'));
                    }
                } catch (error) {
                    finish(error);
                }
            });
    });
}

function pipewireFd(bus, handle, cancellable) {
    return new Promise((resolve, reject) => {
        bus.call_with_unix_fd_list(PORTAL, BASE, SCREEN, 'OpenPipeWireRemote', variant('(oa{sv})', [handle, {}]),
            new GLib.VariantType('(h)'), Gio.DBusCallFlags.NONE, 8000, null, cancellable,
            (connection, result) => {
                try {
                    const [reply, descriptors] = connection.call_with_unix_fd_list_finish(result);
                    resolve(descriptors.get(reply.deepUnpack()[0]));
                } catch (error) {
                    reject(error);
                }
            });
    });
}

function frame(fd, node, serial, cancellable) {
    const launcher = Gio.SubprocessLauncher.new(Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
    launcher.take_fd(fd, 3);
    const target = serial ? `target-object=${serial}` : `path=${node}`;
    const process = launcher.spawnv([GST, '-q', 'pipewiresrc', 'fd=3', target, 'num-buffers=1',
        '!', 'videoconvert', '!', 'videoscale', '!', 'video/x-raw,width=800,height=450,pixel-aspect-ratio=1/1',
        '!', 'pngenc', 'snapshot=true', '!', 'fdsink', 'fd=1']);
    return new Promise((resolve, reject) => {
        const timeout = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 8, () => {
            process.force_exit();
            return GLib.SOURCE_REMOVE;
        });
        const cancelled = cancellable.connect(() => process.force_exit());
        process.communicate_async(null, cancellable, (_proc, result) => {
            if (GLib.MainContext.default().find_source_by_id(timeout))
                GLib.source_remove(timeout);
            cancellable.disconnect(cancelled);
            try {
                const [, bytes] = process.communicate_finish(result);
                if (!process.get_successful() || !bytes.get_size() || bytes.get_size() > LIMIT)
                    throw new Error('A bounded frame could not be read from the selected window');
                resolve(bytes);
            } catch (error) {
                reject(error);
            }
        });
    });
}

function appExclusions() {
    const path = GLib.build_filenamev([GLib.get_user_config_dir(), 'devatlas', 'screen-excluded-apps']);
    const file = Gio.File.new_for_path(path);
    try {
        const info = file.query_info('standard::size,standard::type', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null);
        if (info.get_file_type() !== Gio.FileType.REGULAR || info.get_size() > 4096)
            throw new Error('Window capture exclusions could not be validated');
        const [, bytes] = file.load_contents(null);
        return new Set(new TextDecoder().decode(bytes).split('\n').map(line => line.trim())
            .filter(line => line && !line.startsWith('#')));
    } catch (error) {
        if (error.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.NOT_FOUND))
            return new Set();
        throw error;
    }
}

async function waitForResume(cancellable, paused) {
    while (paused() && !cancellable.is_cancelled()) {
        await new Promise(resolve => GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            resolve();
            return GLib.SOURCE_REMOVE;
        }));
    }
    if (cancellable.is_cancelled())
        throw new Error('Window sharing stopped');
}

export async function captureWindow(cancellable, paused = () => false) {
    if (!GLib.getenv('WAYLAND_DISPLAY') || !GLib.file_test(GST, GLib.FileTest.IS_EXECUTABLE))
        throw new Error('Window sharing requires Wayland and GStreamer PipeWire support');
    const exclusions = appExclusions();
    const bus = Gio.DBus.session;
    let session, closed;
    try {
        const created = await request(bus, 'CreateSession', '(a{sv})', [],
            {session_handle_token: variant('s', token())}, cancellable);
        session = unpack(created.session_handle);
        if (typeof session !== 'string' || !session.startsWith(`${BASE}/session/`))
            throw new Error('Window sharing session could not be validated');
        closed = bus.signal_subscribe(PORTAL, SESSION, 'Closed', session, null,
            Gio.DBusSignalFlags.NONE, () => cancellable.cancel());
        await request(bus, 'SelectSources', '(oa{sv})', [session], {
            types: variant('u', 2), multiple: variant('b', false), cursor_mode: variant('u', 1),
        }, cancellable);
        const started = await request(bus, 'Start', '(osa{sv})', [session, ''], {}, cancellable);
        const streams = unpack(started.streams);
        const [node, props] = streams?.[0] ?? [];
        if (streams?.length !== 1 || !Number.isInteger(node) || node <= 0 ||
            (unpack(props.source_type) !== undefined && unpack(props.source_type) !== 2))
            throw new Error('The portal did not return one selected window');
        // Standard portals can omit application identity. Exclusions fail closed in that case.
        const appId = unpack(props.app_id);
        if (exclusions.size && (typeof appId !== 'string' || exclusions.has(appId)))
            throw new Error('Window identity does not satisfy capture exclusions. Import a screenshot explicitly.');
        const rawSerial = unpack(props['pipewire-serial']);
        const serial = typeof rawSerial === 'number' && Number.isSafeInteger(rawSerial) && rawSerial > 0
            ? String(rawSerial) : null;
        await waitForResume(cancellable, paused);
        const captured = await frame(await pipewireFd(bus, session, cancellable), node, serial, cancellable);
        await waitForResume(cancellable, paused);
        return captured;
    } finally {
        if (closed)
            bus.signal_unsubscribe(closed);
        if (session)
            close(bus, session, SESSION);
    }
}

export function saveWindowFrame(root, bytes, cancellable) {
    const cli = GLib.getenv('DEVATLAS_CLI') || '/usr/bin/devatlas';
    const flags = Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE;
    const process = Gio.Subprocess.new([cli, 'capture', 'import-frame', root], flags);
    return new Promise((resolve, reject) => {
        process.communicate_async(bytes, cancellable, (_process, result) => {
            try {
                const [, out] = process.communicate_finish(result);
                if (!process.get_successful())
                    throw new Error('The selected frame could not be stored privately');
                resolve(JSON.parse(new TextDecoder().decode(out.get_data())));
            } catch (error) {
                reject(error);
            }
        });
    });
}
