import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {bindShortcut} from '../desktop/shortcuts.mjs';

const bus = Gio.DBus.session;
const portal = 'org.freedesktop.portal.Desktop';
const base = '/org/freedesktop/portal/desktop';
const session = `${base}/session/devatlas/test`;
const iface = 'org.freedesktop.portal.GlobalShortcuts';
const mock = `<node><interface name="${iface}">
<method name="CreateSession"><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
<method name="BindShortcuts"><arg type="o" direction="in"/><arg type="a(sa{sv})" direction="in"/>
<arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
</interface></node>`;
const denied = ARGV.includes('--deny');
const loop = new GLib.MainLoop(null, false);
let passed = false;

function respond(options, invocation, code, results) {
    const sender = invocation.get_sender().slice(1).replaceAll('.', '_');
    const token = options.handle_token.deepUnpack();
    const request = `${base}/request/${sender}/${token}`;
    invocation.return_value(new GLib.Variant('(o)', [request]));
    GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
        bus.emit_signal(null, request, 'org.freedesktop.portal.Request', 'Response',
            new GLib.Variant('(ua{sv})', [code, results]));
        return GLib.SOURCE_REMOVE;
    });
}

const object = Gio.DBusExportedObject.wrapJSObject(mock, {
    CreateSessionAsync([options], invocation) {
        respond(options, invocation, denied ? 1 : 0, {session_handle: new GLib.Variant('s', session)});
    },
    BindShortcutsAsync([_session, choices, _parent, options], invocation) {
        if (choices[0][0] !== 'search')
            throw new Error('Search shortcut missing');
        respond(options, invocation, 0, {});
    },
});
object.export(bus, base);
Gio.bus_own_name_on_connection(bus, portal, Gio.BusNameOwnerFlags.NONE, async () => {
    try {
        await bindShortcut(() => {
            passed = !denied;
            loop.quit();
        });
        bus.emit_signal(null, base, iface, 'Activated',
            new GLib.Variant('(osta{sv})', [session, 'search', 1, {}]));
    } catch (error) {
        passed = denied && error.message.includes('declined');
        loop.quit();
    }
}, null);
GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 8, () => {
    loop.quit();
    return GLib.SOURCE_REMOVE;
});
loop.run();
if (!passed)
    throw new Error('Portal shortcut response failed');
print(denied ? 'Shortcut denial handled' : 'Shortcut activation handled');
