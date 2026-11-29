// Exercise the production portal client against a disposable broker and real PipeWire frames.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import System from 'system';
import {captureWindow} from '../desktop/screen-capture.mjs';

const PORTAL = 'org.freedesktop.portal.Desktop';
const BASE = '/org/freedesktop/portal/desktop';
const REQUEST = 'org.freedesktop.portal.Request';
const SESSION = 'org.freedesktop.portal.Session';
const session = `${BASE}/session/devatlas_test/window`;
const node = Number(GLib.getenv('DEVATLAS_TEST_PIPEWIRE_NODE'));
const socketPath = GLib.getenv('DEVATLAS_TEST_PIPEWIRE_SOCKET');
const configDir = GLib.build_filenamev([GLib.get_user_config_dir(), 'devatlas']);
const exclusions = GLib.build_filenamev([configDir, 'screen-excluded-apps']);
const types = (signature, value) => new GLib.Variant(signature, value);
const bus = Gio.DBus.session;
const loop = new GLib.MainLoop(null, false);
let mode = 'grant';
let remoteCalls = 0;
let closes = 0;
let requestClosed = 0;
let status = 0;
let timeout;
const objects = [];

const screenXml = `<node><interface name="org.freedesktop.portal.ScreenCast">
  <method name="CreateSession"><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="SelectSources"><arg type="o" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="Start"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="OpenPipeWireRemote"><arg type="o" direction="in"/><arg type="a{sv}" direction="in"/><arg type="h" direction="out"/></method>
</interface></node>`;
const sessionXml = `<node><interface name="${SESSION}">
    <method name="Close"/><signal name="Closed"><arg type="a{sv}"/></signal></interface></node>`;
const requestXml = `<node><interface name="${REQUEST}">
    <method name="Close"/><signal name="Response"><arg type="u"/><arg type="a{sv}"/></signal></interface></node>`;

function assert(condition, message) {
    if (!condition)
        throw new Error(message);
}

function after(milliseconds, handler) {
    return GLib.timeout_add(GLib.PRIORITY_DEFAULT, milliseconds, () => {
        handler();
        return GLib.SOURCE_REMOVE;
    });
}

function reply(invocation, options, code, data) {
    const caller = invocation.get_sender().slice(1).replaceAll('.', '_');
    const handle = `${BASE}/request/${caller}/${options.handle_token.get_string()[0]}`;
    const object = Gio.DBusExportedObject.wrapJSObject(requestXml, {Close() { requestClosed++; }});
    object.export(bus, handle);
    objects.push(object);
    invocation.return_value(types('(o)', [handle]));
    if (code !== null)
        after(5, () => object.emit_signal('Response', types('(ua{sv})', [code,data])));
}

const portalSession = Gio.DBusExportedObject.wrapJSObject(sessionXml, {Close() { closes++; }});
const screen = Gio.DBusExportedObject.wrapJSObject(screenXml, {
    CreateSessionAsync([options], invocation) {
        reply(invocation, options, 0, {session_handle:types('s',session)});
    },
    SelectSourcesAsync([handle,options], invocation) {
        assert(handle === session && options.types.get_uint32() === 2 && !options.multiple.get_boolean(),
            'a single application window must be selected');
        reply(invocation,options,0,{});
    },
    StartAsync([handle,_window,options], invocation) {
        assert(handle === session, 'unexpected session');
        if (mode === 'deny')
            reply(invocation,options,1,{});
        else if (mode === 'pause')
            reply(invocation,options,null,{});
        else {
            const properties = {source_type:types('u',2)};
            if (mode !== 'missing-identity')
                properties.app_id = types('s','io.github.devatlas.CaptureFixture');
            reply(invocation,options,0,{streams:types('a(ua{sv})',[[node,properties]])});
            if (mode === 'revoke')
                after(60, () => portalSession.emit_signal('Closed', types('(a{sv})',[{}])));
        }
    },
    OpenPipeWireRemoteAsync([handle], invocation) {
        assert(handle === session,'unexpected remote session');
        remoteCalls++;
        const socket = Gio.Socket.new(Gio.SocketFamily.UNIX, Gio.SocketType.STREAM, Gio.SocketProtocol.DEFAULT);
        socket.connect(Gio.UnixSocketAddress.new(socketPath), null);
        const descriptors = Gio.UnixFDList.new();
        const index = descriptors.append(socket.get_fd());
        invocation.return_value_with_unix_fd_list(types('(h)',[index]),descriptors);
        socket.close();
    },
});

async function denied(expected, control = new Gio.Cancellable(), paused = () => false) {
    try {
        await captureWindow(control,paused);
    } catch (error) {
        assert(expected.test(error.message),`unexpected rejection: ${error.message}`);
        return;
    }
    throw new Error('capture unexpectedly succeeded');
}

async function verify() {
    assert(node > 0 && socketPath,'synthetic PipeWire fixture required');
    GLib.mkdir_with_parents(configDir,0o700);
    mode = 'deny';
    await denied(/declined/);
    assert(remoteCalls === 0,'declining must avoid acquiring a PipeWire descriptor');
    mode = 'missing-identity';
    GLib.file_set_contents(exclusions,'io.github.devatlas.CaptureFixture\n');
    await denied(/identity/);
    mode = 'grant';
    await denied(/identity/);
    assert(remoteCalls === 0,'exclusions must prevent acquiring a PipeWire descriptor');
    GLib.file_set_contents(exclusions,'');
    mode = 'pause';
    const cancelled = new Gio.Cancellable();
    after(90, () => cancelled.cancel());
    await denied(/stopp|cancell/i,cancelled);
    await new Promise(resolve => after(30,resolve));
    assert(requestClosed > 0,'cancelling must close an outstanding portal request');

    mode = 'revoke';
    await denied(/stopp|cancell/i,new Gio.Cancellable(),() => true);
    assert(remoteCalls === 0,'revocation while paused must avoid capture');
    mode = 'grant';
    let paused = true;
    after(100, () => {
        assert(remoteCalls === 0,'a paused capture must wait before opening PipeWire');
        paused = false;
    });
    const frame = await captureWindow(new Gio.Cancellable(),() => paused);
    const bytes = frame.get_data();
    assert(bytes[0] === 137 && bytes[1] === 80 && bytes[2] === 78 && bytes[3] === 71,
        'the selected stream must produce a PNG frame');
    assert(remoteCalls === 1 && closes >= 3,'sessions must close after requests');
    print('Verified scoped portal grant, denial, pause, cancellation, revocation and app exclusions with a real PipeWire frame');
}

portalSession.export(bus,session);
screen.export(bus,BASE);
const owner = Gio.bus_own_name_on_connection(bus,PORTAL,Gio.BusNameOwnerFlags.NONE, () => {
    verify().catch(error => {
        logError(error);
        status = 1;
    }).finally(() => loop.quit());
}, () => {});
timeout = after(18000, () => { printerr('Timed out verifying the portal and PipeWire client'); status = 1; loop.quit(); });
loop.run();
if (GLib.MainContext.default().find_source_by_id(timeout))
    GLib.source_remove(timeout);
Gio.bus_unown_name(owner);
for (const object of objects)
    object.unexport();
portalSession.unexport();
screen.unexport();
System.exit(status);
