import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

export const APP = 'io.github.devatlas.DevAtlas';
export const HOST = `${APP}.Host`;
export const HOST_PATH = '/io/github/devatlas/DevAtlas/Host';

export function subprocess(argv, cancellable = null) {
    return new Promise((resolve, reject) => {
        let process;
        try {
            process = Gio.Subprocess.new(argv, Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE);
        } catch (error) {
            reject(error);
            return;
        }
        const cancelled = cancellable?.connect(() => process.send_signal(15));
        process.communicate_utf8_async(null, cancellable, (proc, result) => {
            try {
                const [, output, error] = proc.communicate_utf8_finish(result);
                if (!proc.get_successful())
                    throw new Error(error.trim() || 'DevAtlas request failed');
                resolve(output);
            } catch (error) {
                reject(error);
            } finally {
                if (cancelled)
                    cancellable.disconnect(cancelled);
            }
        });
    });
}

export async function nativeRequest(args, cancellable) {
    const executable = GLib.getenv('DEVATLAS_CLI') || '/usr/bin/devatlas';
    return JSON.parse(await subprocess([executable, '--json', ...args], cancellable));
}

export function hostCall(method, parameters, replySignature, cancellable = null) {
    return new Promise((resolve, reject) => {
        Gio.DBus.session.call(HOST, HOST_PATH, HOST, method, parameters,
            new GLib.VariantType(replySignature), Gio.DBusCallFlags.NONE, 12000, cancellable,
            (connection, result) => {
                try {
                    resolve(connection.call_finish(result).deepUnpack());
                } catch (error) {
                    reject(error);
                }
            });
    });
}

export const flatpak = GLib.file_test('/.flatpak-info', GLib.FileTest.EXISTS);

export async function request(args, cancellable = null) {
    if (!flatpak)
        return nativeRequest(args, cancellable);
    const [output] = await hostCall('Request', new GLib.Variant('(as)', [args]), '(s)', cancellable);
    return JSON.parse(output);
}

export async function startDaemon() {
    if (flatpak)
        return hostCall('Start', null, '()');
    await subprocess(['/usr/bin/systemctl', '--user', 'start', 'devatlas.service']);
}

export function launchNative(args) {
    const program = GLib.getenv('DEVATLAS_DESKTOP') || '/usr/lib/devatlas/devatlas-desktop';
    Gio.Subprocess.new([program, ...args], Gio.SubprocessFlags.NONE);
}

export function fileUri(hex) {
    if (!/^(?:[0-9a-f]{2})+$/i.test(hex) || !hex.startsWith('2f'))
        throw new Error('Invalid native file path');
    let path = 'file://';
    for (let i = 0; i < hex.length; i += 2) {
        const value = hex.slice(i, i + 2);
        path += value === '2f' ? '/' : `%${value}`;
    }
    return path;
}
