import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {APP, HOST, HOST_PATH, launchNative, nativeRequest, startDaemon} from './client.mjs';

const PATH = '/io/github/devatlas/DevAtlas/SearchProvider';
const SHELL = 'org.gnome.Shell.SearchProvider2';
const BUS = `${APP}.SearchProvider`;
const xml = `<node><interface name="${SHELL}">
    <method name="GetInitialResultSet"><arg type="as" direction="in"/><arg type="as" direction="out"/></method>
    <method name="GetSubsearchResultSet"><arg type="as" direction="in"/><arg type="as" direction="in"/><arg type="as" direction="out"/></method>
    <method name="GetResultMetas"><arg type="as" direction="in"/><arg type="aa{sv}" direction="out"/></method>
    <method name="ActivateResult"><arg type="s" direction="in"/><arg type="as" direction="in"/><arg type="u" direction="in"/></method>
    <method name="LaunchSearch"><arg type="as" direction="in"/><arg type="u" direction="in"/></method>
</interface></node>`;
const hostXml = `<node><interface name="${HOST}">
    <method name="Request"><arg type="as" direction="in"/><arg type="s" direction="out"/></method>
    <method name="Activate"><arg type="s" direction="in"/></method>
    <method name="Settings"/>
    <method name="Start"/>
</interface></node>`;

const ids = new Map();
const lifetime = 30_000_000;
let searchBusy = false;
let activation = null;

function query(terms) {
    return terms.slice(0, 24).join(' ').slice(0, 512);
}

function reap() {
    const now = GLib.get_monotonic_time();
    for (const [id, value] of ids) {
        if (value.expiry <= now)
            ids.delete(id);
    }
}

async function search(terms) {
    reap();
    const text = query(terms).trim();
    if (!text || searchBusy)
        return [];
    searchBusy = true;
    try {
        const result = await nativeRequest(['search', '--shell-only', '--deadline-ms', '220',
            '--limit', '6', '--', text]);
        return result.hits.map(hit => {
            const id = GLib.uuid_string_random();
            while (ids.size >= 96)
                ids.delete(ids.keys().next().value);
            ids.set(id, {hit: hit.id, title: hit.path.split('/').at(-1), expiry: GLib.get_monotonic_time() + lifetime});
            return id;
        });
    } catch {
        return [];
    } finally {
        searchBusy = false;
    }
}

async function start() {
    activation ??= startDaemon().finally(() => { activation = null; });
    await activation;
}

function rpc(invocation, body, fallback = null) {
    void (async () => {
        try {
            invocation.return_value(await body());
        } catch (error) {
            if (fallback)
                invocation.return_value(fallback);
            else
                invocation.return_dbus_error(`${APP}.Error.Unavailable`, String(error.message).slice(0, 240));
        }
    })();
}

const provider = {
    GetInitialResultSetAsync([terms], invocation) {
        rpc(invocation, async () => new GLib.Variant('(as)', [await search(terms)]), new GLib.Variant('(as)', [[]]));
    },
    GetSubsearchResultSetAsync([_previous, terms], invocation) {
        this.GetInitialResultSetAsync([terms], invocation);
    },
    GetResultMetasAsync([requested], invocation) {
        rpc(invocation, async () => {
            reap();
            const metas = [];
            for (const id of requested.slice(0, 6)) {
                const cached = ids.get(id);
                if (!cached)
                    continue;
                try {
                    await nativeRequest(['resolve', '--shell-only', '--deadline-ms', '100', cached.hit]);
                    metas.push({id: new GLib.Variant('s', id), name: new GLib.Variant('s', cached.title),
                        'gicon': new GLib.Variant('s', 'text-x-generic-symbolic')});
                } catch {
                    ids.delete(id);
                }
            }
            return new GLib.Variant('(aa{sv})', [metas]);
        }, new GLib.Variant('(aa{sv})', [[]]));
    },
    ActivateResultAsync([id, terms], invocation) {
        rpc(invocation, async () => {
            reap();
            const cached = ids.get(id);
            if (cached) {
                try {
                    await nativeRequest(['resolve', '--shell-only', '--deadline-ms', '150', cached.hit]);
                    launchNative(['--shell-hit', cached.hit]);
                    return null;
                } catch {
                    ids.delete(id);
                }
            }
            launchNative(['--query', query(terms)]);
            return null;
        });
    },
    LaunchSearchAsync([terms], invocation) {
        rpc(invocation, async () => {
            launchNative(['--query', query(terms)]);
            return null;
        });
    },
};

const host = {
    RequestAsync([args], invocation) {
        rpc(invocation, async () => {
            if (args.length > 16 || args.some(value => value.length > 2050))
                throw new Error('Invalid request bounds');
            if (args[0] === 'status' && args.length === 1)
                return new GLib.Variant('(s)', [JSON.stringify(await nativeRequest(args))]);
            if (args[0] !== 'search' || args.at(-2) !== '--')
                throw new Error('The host bridge accepts scoped search and status');
            const flags = args.slice(1, -2);
            for (let i = 0; i < flags.length; i++) {
                if (['--hybrid', '--semantic', '--literal', '--regex'].includes(flags[i]))
                    continue;
                if (['--root', '--limit', '--deadline-ms', '--request-id'].includes(flags[i]) &&
                    /^[\da-f]{1,64}$/i.test(flags[i + 1] || '')) {
                    i++;
                    continue;
                }
                throw new Error('Unsupported search argument');
            }
            const reply = await nativeRequest(args);
            return new GLib.Variant('(s)', [JSON.stringify(reply)]);
        });
    },
    ActivateAsync([id], invocation) {
        rpc(invocation, async () => {
            await nativeRequest(['resolve', '--deadline-ms', '250', '--', id]);
            launchNative(['--hit', id]);
            return null;
        });
    },
    SettingsAsync(_args, invocation) {
        rpc(invocation, async () => { launchNative(['--settings']); return null; });
    },
    StartAsync(_args, invocation) {
        rpc(invocation, async () => { await start(); return null; });
    },
};

const useHost = ARGV[0] === '--host';
const service = Gio.DBusExportedObject.wrapJSObject(useHost ? hostXml : xml, useHost ? host : provider);
const loop = new GLib.MainLoop(null, false);
Gio.bus_own_name(Gio.BusType.SESSION, useHost ? HOST : BUS, Gio.BusNameOwnerFlags.NONE,
    connection => service.export(connection, useHost ? HOST_PATH : PATH),
    null, () => loop.quit());
loop.run();
