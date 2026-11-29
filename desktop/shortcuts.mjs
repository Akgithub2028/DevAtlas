import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

const portal = 'org.freedesktop.portal.Desktop';
const path = '/org/freedesktop/portal/desktop';
const interfaceName = 'org.freedesktop.portal.GlobalShortcuts';

function callPortal(method, parameters, reply, limit = 3000) {
    return new Promise((resolve, reject) => {
        Gio.DBus.session.call(portal, path, interfaceName, method, parameters,
            new GLib.VariantType(reply), Gio.DBusCallFlags.NONE, limit, null,
            (connection, result) => {
                try { resolve(connection.call_finish(result)); } catch (error) { reject(error); }
            });
    });
}

function token() {
    return `devatlas_${GLib.uuid_string_random().replaceAll('-', '_')}`;
}

function request(method, argumentsFor, timeout) {
    const messageToken = token();
    const sender = Gio.DBus.session.get_unique_name().slice(1).replaceAll('.', '_');
    const requestPath = `/org/freedesktop/portal/desktop/request/${sender}/${messageToken}`;
    return new Promise((resolve, reject) => {
        let subscription;
        let timer = 0;
        const close = () => {
            if (timer)
                GLib.source_remove(timer);
            Gio.DBus.session.signal_unsubscribe(subscription);
        };
        subscription = Gio.DBus.session.signal_subscribe(portal, 'org.freedesktop.portal.Request',
            'Response', requestPath, null, Gio.DBusSignalFlags.NONE,
            (_connection, _sender, _objectPath, _interface, _signal, parameters) => {
                close();
                const [code, result] = parameters.deepUnpack();
                if (code === 0)
                    resolve(result);
                else
                    reject(new Error('Shortcut permission was declined.'));
            });
        timer = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, timeout, () => {
            timer = 0;
            close();
            Gio.DBus.session.call(portal, requestPath, 'org.freedesktop.portal.Request', 'Close',
                null, null, Gio.DBusCallFlags.NONE, 1000, null, null);
            reject(new Error('Shortcut request timed out.'));
            return GLib.SOURCE_REMOVE;
        });
        callPortal(method, argumentsFor(new GLib.Variant('s', messageToken)), '(o)')
            .catch(error => { close(); reject(error); });
    });
}

export async function bindShortcut(activate) {
    const created = await request('CreateSession', handle_token => new GLib.Variant('(a{sv})', [{
        handle_token, session_handle_token: new GLib.Variant('s', token()),
    }]), 10);
    const session = created.session_handle.deepUnpack();
    try {
        await request('BindShortcuts', handle_token => new GLib.Variant('(oa(sa{sv})sa{sv})', [
            session,
            [['search', {description: new GLib.Variant('s', 'Open DevAtlas search'),
                preferred_trigger: new GLib.Variant('s', 'CTRL+ALT+SPACE')}]],
            '',
            {handle_token},
        ]), 45);
    } catch (error) {
        Gio.DBus.session.call(portal, session, 'org.freedesktop.portal.Session', 'Close',
            null, null, Gio.DBusCallFlags.NONE, 1000, null, null);
        throw error;
    }
    return Gio.DBus.session.signal_subscribe(portal, interfaceName, 'Activated', path,
        null, Gio.DBusSignalFlags.NONE, (_connection, _sender, _path, _interface, _signal, value) => {
            const [handle, id, _timestamp, options] = value.deepUnpack();
            if (handle === session && id === 'search')
                activate(options.activation_token?.deepUnpack());
        });
}
