import {captureWindow, saveWindowFrame} from './screen-capture.mjs';
import Adw from 'gi://Adw?version=1';
import Gdk from 'gi://Gdk?version=4.0';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Gtk from 'gi://Gtk?version=4.0';
import Pango from 'gi://Pango';

import {APP, fileUri, flatpak, hostCall, request, startDaemon} from './client.mjs';
import {bindShortcut} from './shortcuts.mjs';
import {playFrom} from './media.mjs';

const modes = ['Lexical', 'Hybrid', 'Semantic', 'Literal', 'Regex'];
const flags = [[], ['--hybrid'], ['--semantic'], ['--literal'], ['--regex']];
const kinds = ['All types', 'Code', 'PDF', 'Notebook', 'Image', 'Audio', 'Video', 'Git'];
const application = new Adw.Application({
    application_id: flatpak ? `${APP}.Sandbox` : APP,
    flags: Gio.ApplicationFlags.HANDLES_COMMAND_LINE,
});
let window, overlay, query, mode, kind, scope, list, summary, workload, stack, settings, remoteSearch, nextResults;
let roots = [];
let selectedRoot = '';
let timer = 0;
let inflight = null;
let requestId = null;
let portalBinding = 0;
let daemonReady = Promise.resolve();
let sequence = 0;
let searchCursor = '';
let resultCount = 0;

function accessible(widget, name) {
    widget.update_property([Gtk.AccessibleProperty.LABEL], [name]);
    return widget;
}

function searchFilter(values, name, description) {
    const filter = accessible(Gtk.DropDown.new(Gtk.StringList.new(values), null), name);
    filter.update_property([Gtk.AccessibleProperty.DESCRIPTION], [description]);
    return filter;
}

function label(text, options = {}) {
    return new Gtk.Label({label: text, xalign: 0, ...options});
}

function toast(message) {
    overlay.add_toast(new Adw.Toast({title: String(message).slice(0, 240)}));
}

function locationText(hit) {
    const loc = hit.location;
    if (!loc)
        return hit.line ? `Line ${hit.line}` : '';
    if (loc.kind === 'pdf_page')
        return `Page ${loc.page}`;
    if (loc.kind === 'notebook_cell')
        return `Cell ${loc.index}`;
    if (loc.kind === 'media') {
        const seconds = Math.floor(loc.start_ms / 1000);
        return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
    }
    if (loc.kind === 'git_commit')
        return loc.oid.slice(0, 10);
    if (loc.kind === 'symbol' || loc.kind === 'import')
        return `${loc.symbol} · ${loc.line}:${loc.column}`;
    if (loc.width)
        return `OCR · ${loc.confidence}%`;
    return '';
}

function resultTitle(hit) {
    const name = hit.path.split('/').filter(Boolean).at(-1) || hit.path;
    if (hit.kind === 'git')
        return hit.snippet.split('\n')[0] || locationText(hit);
    return name;
}

function resultRow(hit) {
    const row = new Adw.ActionRow({
        title: resultTitle(hit),
        subtitle: [hit.host || hit.workspace, hit.kind, locationText(hit),
            hit.evidence === 'visual_similarity' ? 'Visual match' :
            hit.evidence === 'text_similarity' ? 'Semantic match' : ''].filter(Boolean).join(' · '),
        title_lines: 1,
        subtitle_lines: 1,
        use_markup: false,
        activatable: true,
    });
    row.add_suffix(new Gtk.Image({icon_name: 'go-next-symbolic'}));
    row.connect('activated', () => preview(hit.id, hit.host));
    return row;
}

function clearList(widget) {
    let child;
    while ((child = widget.get_first_child()))
        widget.remove(child);
}

function queueSearch() {
    searchCursor = '';
    nextResults?.set_visible(false);
    if (timer)
        GLib.source_remove(timer);
    timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 170, () => {
        timer = 0;
        search();
        return GLib.SOURCE_REMOVE;
    });
}

async function search(continuation = '') {
    const revision = ++sequence;
    if (inflight) {
        inflight.cancel();
        if (requestId && !flatpak)
            request(['cancel', requestId]).catch(() => {});
    }
    const cancellable = new Gio.Cancellable();
    inflight = cancellable;
    requestId = String(GLib.get_monotonic_time() * 1000 + revision % 1000);
    const text = query.get_text().trim();
    if (!text && kind.get_selected() === 0) {
        clearList(list);
        stack.set_visible_child_name('welcome');
        summary.set_label('');
        return;
    }
    if (mode.get_selected() >= 3 && kind.get_selected() !== 0) {
        summary.set_label('File-type filters are available with lexical and semantic search.');
        return;
    }
    const args = ['search', '--request-id', requestId, '--limit', '40', '--deadline-ms',
        mode.get_selected() === 1 || mode.get_selected() === 2 ? '12000' : '2500'];
    args.push(...flags[mode.get_selected()]);
    const federated = !flatpak && !selectedRoot && remoteSearch.get_active();
    if (federated) {
        args[args.indexOf('--deadline-ms') + 1] = '6000';
        args[args.indexOf('--limit') + 1] = '12';
        args.push('--remote');
        if (continuation)
            args.push('--cursor', continuation);
    }
    if (selectedRoot)
        args.push('--root', selectedRoot);
    const filter = kind.get_selected() ? `kind:${kinds[kind.get_selected()].toLowerCase()}` : '';
    args.push('--', `${filter} ${text}`.trim());
    summary.set_label('Searching…');
    nextResults.set_visible(false);
    try {
        if (!federated)
            await daemonReady;
        const output = await request(args, cancellable);
        if (revision !== sequence)
            return;
        showResults(output, federated, Boolean(continuation));
    } catch (error) {
        if (!cancellable.is_cancelled() && revision === sequence) {
            clearList(list);
            summary.set_label(error.message);
            stack.set_visible_child_name('results');
        }
    } finally {
        if (revision === sequence) {
            inflight = null;
            requestId = null;
        }
    }
}

function showResults(output, federated = false, append = false) {
    if (!append) {
        clearList(list);
        resultCount = 0;
    }
    for (const hit of output.hits) {
        list.append(resultRow(hit));
        resultCount++;
    }
    const details = output.coverage?.filter(item => item.state !== 'searched')
        .map(item => `${item.host} · ${item.error || 'Partial coverage'}`) || [];
    summary.set_label([`${resultCount} results`, ...details,
        output.partial && !details.length ? 'Index coverage is partial' : ''].filter(Boolean).join('\n'));
    searchCursor = federated ? output.cursor : '';
    nextResults.set_visible(Boolean(searchCursor));
    stack.set_visible_child_name('results');
}

async function refresh() {
    try {
        const status = await request(['status']);
        roots = status.roots;
        const chosen = selectedRoot;
        scope.set_model(Gtk.StringList.new(['All workspaces', ...roots.map(root =>
            `${root.workspace} · ${root.path.split('/').filter(Boolean).at(-1) || '/'}`)]));
        const index = roots.findIndex(r => r.id === chosen);
        scope.set_selected(index + 1);
        workload.set_label([
            `${status.files.toLocaleString()} files`,
            `${((status.bytes ?? 0) / 1_000_000).toFixed(1)} MB indexed`,
            status.enrichment_pending ? `${status.enrichment_pending} analyses queued` : '',
            status.enrichment_pause ? `Analysis paused (${status.enrichment_pause})` : '',
            status.enrichment_partial ? `${status.enrichment_partial} partial` : '',
        ].filter(Boolean).join(' · '));
        return status;
    } catch (error) {
        workload.set_label('Daemon unavailable');
        return null;
    }
}

function selectScope(id) {
    selectedRoot = id;
    scope.set_selected(roots.findIndex(r => r.id === id) + 1);
}

async function preview(id, host = null) {
    try {
        if (host) {
            const result = await request(['hit', id]);
            showPreview(result.hits[0], '');
            return;
        }
        await daemonReady;
        if (flatpak) {
            await hostCall('Activate', new GLib.Variant('(s)', [id]), '()');
            return;
        }
        const result = await request(['hit', id]);
        const hit = result.hits[0];
        if (!hit)
            throw new Error('This result is unavailable');
        let png = '';
        if (hit.kind === 'pdf' || hit.kind === 'image') {
            try {
                png = (await request(['preview', '--deadline-ms', '7000', id])).preview_png;
            } catch (error) {
                toast(error.message);
            }
        }
        showPreview(hit, png);
    } catch (error) {
        toast(error.message);
    }
}

async function showStorage() {
    await daemonReady;
    const root = roots.find(item => item.id === selectedRoot) ?? (roots.length === 1 ? roots[0] : null);
    if (!root)
        throw new Error('Select a workspace to review its storage');
    const review = await request(['storage', 'review', root.id]);
    const dialog = new Adw.Dialog({title: `Storage review · ${root.workspace}`, content_width: 740, content_height: 520});
    const rows = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 12,
        margin_top: 18, margin_bottom: 18, margin_start: 18, margin_end: 18});
    const add = text => rows.append(label(text, {wrap: true, wrap_mode: Pango.WrapMode.WORD_CHAR, selectable: true}));
    const metadata = new Intl.NumberFormat();
    add(`${review.exact_groups.length} exact duplicate groups · ${metadata.format(review.hashed_bytes)} bytes checked`);
    if (review.partial)
        add('Duplicate review reached its hashing limit');
    for (const group of review.exact_groups) {
        add(`${metadata.format(group.bytes)} bytes per file · ${group.distinct_inodes} distinct inodes\n` +
            group.copies.map(item => `${item.path}${item.protected ? ' · protected' : ''}`).join('\n'));
    }
    for (const item of review.candidates) {
        const use = item.last_recorded_use_utc_ms ? new Date(item.last_recorded_use_utc_ms).toLocaleString() : 'unknown';
        add(`${item.path} · ${item.reason.replaceAll('_', ' ')} · last recorded use ${use}${item.protected ? ' · protected' : ''}`);
    }
    for (const pair of review.screenshot_variants) {
        const compare = new Gtk.Button({label: `Compare ${pair.paths[0]} and ${pair.paths[1]}`, halign: Gtk.Align.START});
        compare.connect('clicked', async () => {
            try {
                const images = await Promise.all(pair.paths.map(async path => {
                    const file = Gio.File.new_for_path(root.path).resolve_relative_path(path);
                    const found = await request(['inspect', '--', file.get_path()]);
                    const hit = found.hits[0];
                    if (!hit || hit.root !== root.id)
                        throw new Error('Screenshot is no longer in this workspace');
                    const preview = await request(['preview', '--deadline-ms', '7000', hit.id]);
                    const bytes = Uint8Array.from(preview.preview_png.match(/../g), value => Number.parseInt(value,16));
                    const picture = Gtk.Picture.new_for_paintable(Gdk.Texture.new_from_bytes(GLib.Bytes.new(bytes)));
                    accessible(picture, path);
                    picture.set_size_request(220, 170);
                    picture.set_can_shrink(true);
                    picture.set_hexpand(true);
                    return picture;
                }));
                const comparison = new Gtk.Box({spacing: 8, homogeneous: true});
                for (const picture of images)
                    comparison.append(picture);
                rows.insert_child_after(comparison, compare);
                compare.set_sensitive(false);
            } catch (error) {
                toast(error.message);
            }
        });
        rows.append(compare);
    }
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(new Adw.HeaderBar());
    toolbar.set_content(new Gtk.ScrolledWindow({child: rows, vexpand: true}));
    dialog.set_child(toolbar);
    dialog.present(window);
}

async function showBackupPreview() {
    const root = roots.find(item => item.id === selectedRoot) ?? (roots.length === 1 ? roots[0] : null);
    if (!root)
        throw new Error('Select an approved workspace to preview its backup');
    const snapshots = await request(['workspace', 'list', root.id]);
    const dialog = new Adw.Dialog({title: 'Preview workspace backup', content_width: 610, content_height: 540});
    const content = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 12,
        margin_top: 18, margin_bottom: 18, margin_start: 18, margin_end: 18});
    const choices = new Map();
    const files = new Map();
    const logical = GLib.uuid_string_random().replaceAll('-', '');
    if (snapshots.length)
        content.append(label('Snapshot metadata'));
    else
        content.append(label('This workspace has no saved snapshots.'));
    for (const snapshot of snapshots) {
        const option = new Gtk.CheckButton({label: snapshot.label});
        choices.set(option, snapshot.id);
        content.append(option);
    }
    const fileList = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 4});
    content.append(fileList);
    const addFile = new Gtk.Button({label: 'Select a file to include', halign: Gtk.Align.START});
    addFile.connect('clicked', () => {
        const directory = Gio.File.new_for_path(root.path);
        const chooser = new Gtk.FileDialog({title: 'Select a file to include', initial_folder: directory});
        chooser.open(window, null, (self, result) => {
            try {
                const file = self.open_finish(result);
                const relative = directory.get_relative_path(file);
                if (!relative)
                    throw new Error('Select a file within this workspace');
                if (!files.has(relative)) {
                    const option = new Gtk.CheckButton({label: relative, active: true});
                    files.set(relative, option);
                    fileList.append(option);
                }
            } catch (error) {
                if (!error.matches?.(Gtk.DialogError, Gtk.DialogError.DISMISSED))
                    toast(error.message);
            }
        });
    });
    const summary = label('', {wrap: true, selectable: true});
    const preview = new Gtk.Button({label: 'Calculate backup size', halign: Gtk.Align.START});
    preview.connect('clicked', async () => {
        preview.set_sensitive(false);
        try {
            const args = ['backup', 'preview', root.id, logical];
            for (const [option, id] of choices)
                if (option.get_active())
                    args.push('--snapshot', id);
            for (const [path, option] of files)
                if (option.get_active())
                    args.push('--file', path);
            const {selection} = await request(args);
            const objects = [...selection.metadata, ...selection.explicit_files];
            summary.set_label([`${objects.length} items · ${GLib.format_size(selection.bytes)}`,
                ...objects.map(object => `${object.name} · ${GLib.format_size(object.bytes)}`)].join('\n'));
        } catch (error) {
            summary.set_label(error.message);
        } finally {
            preview.set_sensitive(true);
        }
    });
    for (const widget of [addFile, preview, summary])
        content.append(widget);
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(new Adw.HeaderBar());
    toolbar.set_content(new Gtk.ScrolledWindow({child: content, vexpand: true}));
    dialog.set_child(toolbar);
    dialog.present(window);
}

async function showTimeline() {
    await daemonReady;
    const root = roots.find(item => item.id === selectedRoot) ?? (roots.length === 1 ? roots[0] : null);
    if (!root)
        throw new Error('Select a workspace to view its timeline');
    const dialog = new Adw.Dialog({title: `Timeline · ${root.workspace}`, content_width: 700, content_height: 560});
    const content = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 12,
        margin_top: 18, margin_bottom: 18, margin_start: 18, margin_end: 18});
    const rows = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 8});
    const controls = new Gtk.Box({spacing: 8});
    const field = accessible(new Gtk.SearchEntry({hexpand: true, placeholder_text: 'Search private captures'}),
        'Search private captures');
    const lock = new Gtk.Button({label: 'Unlock vault'});
    const screenshot = new Gtk.Button({label: 'Import screenshot'});
    const screen = new Gtk.Button({label: 'Capture window'});
    const stop = new Gtk.Button({label: 'Stop sharing', visible: false});
    const pause = new Gtk.Button({label: 'Pause capture', visible: false});
    let sharing = null;
    let paused = false;
    const history = new Gtk.Button({label: 'Show timeline'});
    const next = new Gtk.Button({label: 'Older events', visible: false});
    let cursor = null;
    const status = async () => {
        const vault = await request(['vault', 'status']);
        lock.set_label(vault.unlocked ? 'Lock vault' : 'Unlock vault');
        field.set_sensitive(vault.unlocked);
        screenshot.set_sensitive(vault.unlocked);
        screen.set_sensitive(vault.unlocked && !sharing);
        return vault.unlocked;
    };
    const clear = () => {
        for (let child = rows.get_first_child(); child; child = rows.get_first_child())
            rows.remove(child);
    };
    const add = (text, button = null, callback = null) => {
        const row = new Gtk.Box({spacing: 10});
        row.append(label(text, {wrap: true, wrap_mode: Pango.WrapMode.WORD_CHAR, hexpand: true, selectable: true}));
        if (button) {
            const open = new Gtk.Button({label: button, valign: Gtk.Align.CENTER});
            open.connect('clicked', () => callback().catch(error => toast(error.message)));
            row.append(open);
        }
        rows.append(row);
    };
    const date = utc => new Date(utc).toLocaleString();
    const showCapture = async id => {
        const capture = await request(['vault', 'hit', root.id, id]);
        clear();
        add(`${capture.kind} · ${date(capture.utc_ms)} · ${capture.cwd}`);
        if (capture.image_bytes_hex) {
            const hex = capture.image_bytes_hex;
            const bytes = Uint8Array.from(hex.match(/../g), byte => Number.parseInt(byte, 16));
            const picture = Gtk.Picture.new_for_paintable(Gdk.Texture.new_from_bytes(GLib.Bytes.new(bytes)));
            accessible(picture, 'Imported screenshot');
            picture.set_size_request(-1, 240);
            picture.set_can_shrink(true);
            rows.append(picture);
        }
        if (capture.body)
            add(capture.body);
        next.set_visible(false);
    };
    const events = async (before = null) => {
        const page = await request(['timeline', root.id, ...(before ? ['--before', before] : [])]);
        clear();
        if (!page.events.length)
            add('No recorded events');
        for (const event of page.events) {
            const source = event.source;
            const detail = source.path || source.cwd || source.oid || source.id || '';
            const caption = `${date(event.utc_ms)} · ${event.kind} · ${detail}`;
            if (event.kind === 'capture') {
                add(caption, 'Open capture', () => showCapture(source.id));
            } else if (event.kind === 'file' && source.action !== 'removed') {
                add(caption, 'Inspect file', async () => {
                    const file = Gio.File.new_for_path(root.path).resolve_relative_path(source.path);
                    const result = await request(['inspect', '--', file.get_path()]);
                    if (result.hits[0]) {
                        dialog.close();
                        await preview(result.hits[0].id);
                    }
                });
            } else {
                add(caption);
            }
        }
        cursor = page.next;
        next.set_visible(Boolean(cursor));
    };
    lock.connect('clicked', async () => {
        try {
            const unlocked = await status();
            await request(['vault', unlocked ? 'lock' : 'unlock']);
            await status();
            if (unlocked) {
                sharing?.cancel();
                field.set_text('');
                await events();
            }
        } catch (error) {
            toast(error.message);
        }
    });
    screenshot.connect('clicked', () => {
        const selector = new Gtk.FileDialog({title: 'Choose a screenshot to import privately'});
        selector.open(window, null, (fileDialog, result) => {
            let file;
            try {
                file = fileDialog.open_finish(result);
            } catch {
                return;
            }
            if (file?.is_native())
                request(['capture', 'import-screenshot', root.id, file.get_path()])
                    .then(showCapture).catch(error => toast(error.message));
        });
    });
    stop.connect('clicked', () => sharing?.cancel());
    pause.connect('clicked', () => {
        paused = !paused;
        pause.set_label(paused ? 'Resume capture' : 'Pause capture');
    });
    dialog.connect('closed', () => sharing?.cancel());
    screen.connect('clicked', async () => {
        sharing = new Gio.Cancellable();
        screen.set_sensitive(false);
        stop.set_visible(true);
        pause.set_visible(true);
        paused = false;
        pause.set_label('Pause capture');
        try {
            const frame = await captureWindow(sharing, () => paused);
            clear();
            const picture = Gtk.Picture.new_for_paintable(Gdk.Texture.new_from_bytes(frame));
            accessible(picture, 'Preview of selected window');
            picture.set_size_request(-1, 250);
            picture.set_can_shrink(true);
            rows.append(picture);
            const decision = new Gtk.Box({spacing: 8});
            const retain = new Gtk.Button({label: 'Save to private vault'});
            const discard = new Gtk.Button({label: 'Discard frame'});
            retain.connect('clicked', () => {
                retain.set_sensitive(false);
                saveWindowFrame(root.id, frame, new Gio.Cancellable())
                    .then(showCapture).catch(error => toast(error.message));
            });
            discard.connect('clicked', () => events().catch(error => toast(error.message)));
            decision.append(retain);
            decision.append(discard);
            rows.append(decision);
        } catch (error) {
            toast(error.message);
        } finally {
            sharing = null;
            stop.set_visible(false);
            pause.set_visible(false);
            await status().catch(error => toast(error.message));
        }
    });
    field.connect('activate', async () => {
        try {
            const hits = await request(['vault', 'search', root.id, field.get_text().trim()]);
            clear();
            next.set_visible(false);
            if (!hits.length)
                add('No private matches');
            for (const hit of hits)
                add(`${date(hit.utc_ms)} · ${hit.kind}\n${hit.snippet}`, 'Open capture', () => showCapture(hit.id));
        } catch (error) {
            toast(error.message);
        }
    });
    history.connect('clicked', () => events().catch(error => toast(error.message)));
    next.connect('clicked', () => events(cursor).catch(error => toast(error.message)));
    for (const widget of [field, lock, screenshot])
        controls.append(widget);
    const screenControls = new Gtk.Box({spacing: 8});
    screenControls.append(screen);
    screenControls.append(pause);
    screenControls.append(stop);
    for (const widget of [controls, screenControls, history, rows, next])
        content.append(widget);
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(new Adw.HeaderBar());
    toolbar.set_content(new Gtk.ScrolledWindow({child: content, vexpand: true}));
    dialog.set_child(toolbar);
    await status();
    await events();
    dialog.present(window);
}

async function showLineage(path) {
    await daemonReady;
    const graph = await request(['lineage', 'path', path]);
    const dialog = new Adw.Dialog({title: 'Artifact history', content_width: 650, content_height: 480});
    const content = new Gtk.Box({orientation: Gtk.Orientation.VERTICAL, spacing: 12,
        margin_top: 18, margin_bottom: 18, margin_start: 18, margin_end: 18});
    const add = (text, bold = false) => {
        const row = label(text, {wrap: true, wrap_mode: Pango.WrapMode.WORD_CHAR, selectable: true});
        if (bold)
            row.add_css_class('heading');
        content.append(row);
    };
    const states = {unknown: 'Producer unknown', candidate: 'Candidate producer',
        observed: 'Observed producer', competing: 'Competing candidates'};
    add(graph.path, true);
    add(states[graph.producer_state] || states.unknown);
    if (graph.partial)
        add('Showing recent evidence within the history limit');
    if (graph.edges.length === 0)
        add('No recorded evidence for this file');
    for (const edge of graph.edges) {
        const time = new Date(edge.utc_ms).toLocaleString();
        add(`${edge.evidence} · ${edge.relation.replaceAll('_', ' ')} · ${time}`, true);
        add(`${edge.path} · run ${edge.run}\n${edge.reason}${edge.digest ? `\nBLAKE3 ${edge.digest}` : ''}`);
    }
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(new Adw.HeaderBar());
    toolbar.set_content(new Gtk.ScrolledWindow({child: content, vexpand: true}));
    dialog.set_child(toolbar);
    dialog.present(window);
}

function showPreview(hit, png) {
    const dialog = new Adw.Dialog({ title: resultTitle(hit), content_width: 680, content_height: 470 });
    const bar = new Adw.HeaderBar();
    const content = new Gtk.Box({
        orientation: Gtk.Orientation.VERTICAL, spacing: 14,
        margin_top: 20, margin_bottom: 24, margin_start: 24, margin_end: 24,
    });
    const path = label(hit.host ? `${hit.host}:${hit.path}` : hit.path,
        {wrap: true, wrap_mode: Pango.WrapMode.WORD_CHAR, selectable: true});
    path.add_css_class('dim-label');
    content.append(path);
    if (locationText(hit))
        content.append(label(locationText(hit)));
    if (png) {
        const bytes = new Uint8Array(png.length / 2);
        for (let i = 0; i < bytes.length; i++)
            bytes[i] = Number.parseInt(png.slice(i * 2, i * 2 + 2), 16);
        const image = Gtk.Picture.new_for_paintable(Gdk.Texture.new_from_bytes(GLib.Bytes.new(bytes)));
        accessible(image, 'Preview of the matched image or page');
        image.set_size_request(-1, 260);
        image.set_can_shrink(true);
        content.append(image);
    }
    if (hit.snippet) {
        const body = label(hit.snippet, {selectable: true, wrap: true, wrap_mode: Pango.WrapMode.WORD_CHAR});
        if (['code', 'notebook', 'git', 'log'].includes(hit.kind))
            body.add_css_class('monospace');
        content.append(body);
    }
    if (hit.kind !== 'git' && !hit.host) {
        const actions = new Gtk.Box({spacing: 8});
        const open = new Gtk.Button({label: 'Open original'});
        open.add_css_class('suggested-action');
        open.connect('clicked', () => openOriginal(hit.id).catch(error => toast(error.message)));
        actions.append(open);
        const history = new Gtk.Button({label: 'What produced this?'});
        history.connect('clicked', () => showLineage(hit.path).catch(error => toast(error.message)));
        actions.append(history);
        if (['video', 'audio'].includes(hit.kind)) {
            const play = new Gtk.Button({label: 'Play from match'});
            play.connect('clicked', async () => {
                try {
                    const live = (await request(['resolve', hit.id])).hits[0];
                    const media = playFrom(fileUri(live.path_bytes), live.location?.start_ms || 0, toast);
                    content.append(new Gtk.Video({media_stream: media, height_request: 260}));
                    play.set_sensitive(false);
                } catch (error) {
                    toast(error.message);
                }
            });
            actions.append(play);
        }
        content.append(actions);
    }
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(bar);
    toolbar.set_content(new Gtk.ScrolledWindow({child: content, vexpand: true}));
    dialog.set_child(toolbar);
    dialog.present(window);
}

async function openOriginal(id) {
    const hit = (await request(['resolve', id])).hits[0];
    if (!hit || hit.kind === 'git')
        return;
    if (hit.kind === 'code' && hit.line && !hit.path.includes('\ufffd')) {
        const editor = GLib.find_program_in_path('code') || GLib.find_program_in_path('codium');
        if (editor) {
            Gio.Subprocess.new([editor, '--goto', `${hit.path}:${hit.line}:${hit.location?.column || 1}`],
                Gio.SubprocessFlags.NONE);
            return;
        }
    }
    const uri = fileUri(hit.path_bytes);
    if (hit.location?.kind === 'pdf_page') {
        const viewer = GLib.find_program_in_path('evince') || GLib.find_program_in_path('papers');
        if (viewer) {
            Gio.Subprocess.new([viewer, '--page-index', String(hit.location.page), uri], Gio.SubprocessFlags.NONE);
            return;
        }
    }
    Gio.AppInfo.launch_default_for_uri(uri, null);
}

async function chooseRoot() {
    const picker = new Gtk.FileDialog({title: 'Approve a workspace folder', modal: true});
    picker.select_folder(window, null, async (dialog, task) => {
        try {
            const file = dialog.select_folder_finish(task);
            const path = file.get_path();
            if (!path)
                throw new Error('Choose a folder on this computer.');
            const name = file.get_basename().slice(0, 64) || 'Workspace';
            const reply = await request(['roots', 'add', '--workspace', name, '--', path]);
            await refresh();
            selectScope(reply.roots[0].id);
            settings?.close();
            query.grab_focus();
        } catch (error) {
            if (!error.matches?.(Gtk.DialogError, Gtk.DialogError.DISMISSED))
                toast(error.message);
        }
    });
}

async function showSettings() {
    if (flatpak) {
        await hostCall('Settings', null, '()');
        return;
    }
    await daemonReady;
    const status = await refresh();
    const dialog = new Adw.PreferencesDialog({title: 'DevAtlas Settings'});
    const page = new Adw.PreferencesPage();
    const workspaces = new Adw.PreferencesGroup({title: 'Approved folders'});
    const add = new Adw.ActionRow({title: 'Add a folder', activatable: true});
    add.add_prefix(new Gtk.Image({icon_name: 'list-add-symbolic'}));
    add.connect('activated', chooseRoot);
    workspaces.add(add);
    for (const root of roots) {
        const row = new Adw.ActionRow({title: root.workspace, subtitle: root.path, use_markup: false,
            title_lines: 1, subtitle_lines: 2});
        const remove = accessible(new Gtk.Button({icon_name: 'edit-delete-symbolic',
            valign: Gtk.Align.CENTER}), 'Remove this approved folder');
        remove.connect('clicked', async () => {
            const confirm = new Adw.AlertDialog({heading: 'Remove access to this folder?',
                body: root.path});
            confirm.add_response('cancel', 'Cancel');
            confirm.add_response('remove', 'Remove');
            confirm.set_response_appearance('remove', Adw.ResponseAppearance.DESTRUCTIVE);
            confirm.set_default_response('cancel');
            confirm.choose(window, null, async (self, result) => {
                if (self.choose_finish(result) !== 'remove')
                    return;
                try {
                    await request(['roots', 'remove', root.id]);
                    workspaces.remove(row);
                    await refresh();
                    queueSearch();
                } catch (error) {
                    toast(error.message);
                }
            });
        });
        const shell = accessible(new Gtk.Switch({
            active: root.shell_search, valign: Gtk.Align.CENTER,
            tooltip_text: 'Show this folder in GNOME Overview',
        }), 'Show this folder in GNOME Overview');
        shell.connect('state-set', (_widget, enabled) => {
            request(['roots', 'shell', root.id, enabled ? 'on' : 'off']).then(() => {
                shell.set_state(enabled);
                shell.set_active(enabled);
            }).catch(error => {
                shell.set_active(shell.get_state());
                toast(error.message);
            });
            return true;
        });
        row.add_suffix(shell);
        row.add_suffix(remove);
        workspaces.add(row);
    }
    const processing = new Adw.PreferencesGroup({title: 'Index and CPU packs'});
    const pause = new Adw.ActionRow({title: status?.enrichment_pause === 'user' ?
        'Resume background analysis' : 'Pause background analysis', activatable: true});
    pause.connect('activated', async () => {
        try {
            await request(['enrichment', status?.enrichment_pause === 'user' ? 'resume' : 'pause']);
            await refresh();
            dialog.close();
        } catch (error) {
            toast(error.message);
        }
    });
    processing.add(pause);
    for (const pack of status?.models?.packs || [])
        processing.add(new Adw.ActionRow({title: pack.name, subtitle: `${pack.state} · ${(pack.bytes / 1_000_000).toFixed(1)} MB`}));
    const shortcuts = new Adw.PreferencesGroup({title: 'Shortcuts'});
    const shortcut = new Adw.ActionRow({title: portalBinding ? 'Global shortcut active' : 'Register a global shortcut',
        subtitle: 'In-app search shortcut: Ctrl+K', activatable: !portalBinding});
    shortcut.connect('activated', async () => {
        if (portalBinding)
            return;
        shortcut.set_activatable(false);
        try {
            portalBinding = await bindShortcut(token => {
                if (token)
                    window.set_startup_id(token);
                window.present();
                query.grab_focus();
            });
            application.hold();
            shortcut.set_title('Global shortcut active');
        } catch {
            shortcut.set_title('Desktop shortcut setup');
            shortcut.set_subtitle('Set a custom shortcut in system settings for devatlas open-search.');
            shortcut.set_activatable(true);
        }
    });
    shortcuts.add(shortcut);
    page.add(workspaces);
    const backup = new Adw.PreferencesGroup({title: 'Workspace backup'});
    const backupPreview = new Adw.ActionRow({title: 'Preview backup scope', activatable: true});
    backupPreview.connect('activated', () => showBackupPreview().catch(error => toast(error.message)));
    backup.add(backupPreview);
    page.add(backup);
    const account = new Adw.PreferencesGroup({title: 'Developer Pro account'});
    const session = new Adw.ActionRow({title: 'Account sign-in', use_markup: false});
    const sessionAction = new Gtk.Button({label: 'Sign in', valign: Gtk.Align.CENTER, sensitive: false});
    let signedIn = false;
    const updateSession = async () => {
        const state = await request(['account', 'status']);
        account.set_visible(state.configured);
        signedIn = state.signed_in;
        session.set_subtitle(state.configured ? (signedIn ? 'Signed in' : 'Signed out') :
            'Configure the account provider with devatlas account configure.');
        sessionAction.set_label(signedIn ? 'Sign out' : 'Sign in');
        sessionAction.set_sensitive(state.configured);
    };
    sessionAction.connect('clicked', async () => {
        sessionAction.set_sensitive(false);
        try {
            await request(['account', signedIn ? 'sign-out' : 'sign-in']);
            await updateSession();
        } catch (error) {
            toast(error.message);
            sessionAction.set_sensitive(true);
        }
    });
    session.add_suffix(sessionAction);
    account.add(session);
    account.set_visible(false);
    page.add(account);
    updateSession().catch(error => session.set_subtitle(error.message));
    const hosts = new Adw.PreferencesGroup({title: 'Enrolled SSH hosts'});
    try {
        const enrolled = await request(['remote', 'list']);
        for (const host of enrolled) {
            const row = new Adw.ActionRow({title: host.alias,
                subtitle: `Root ${host.root}\n${host.fingerprint}`, use_markup: false});
            const status = new Gtk.Button({label: 'Check connection', valign: Gtk.Align.CENTER});
            status.connect('clicked', async () => {
                status.set_sensitive(false);
                try {
                    const result = await request(['remote', 'status', host.alias]);
                    toast(`${result.workspace} · ${result.coverage} · ${result.latency_ms} ms`);
                } catch (error) {
                    toast(error.message);
                } finally {
                    status.set_sensitive(true);
                }
            });
            const revoke = new Gtk.Button({label: 'Revoke', valign: Gtk.Align.CENTER});
            revoke.connect('clicked', async () => {
                try {
                    await request(['remote', 'revoke', host.alias]);
                    hosts.remove(row);
                    clearList(list);
                    queueSearch();
                } catch (error) {
                    toast(error.message);
                }
            });
            row.add_suffix(status);
            row.add_suffix(revoke);
            hosts.add(row);
        }
        if (!enrolled.length)
            hosts.set_description('Verify a host key and add a shared root with devatlas remote enroll.');
    } catch (error) {
        hosts.set_description(error.message);
    }
    page.add(hosts);
    page.add(processing);
    page.add(shortcuts);
    dialog.add(page);
    settings = dialog;
    dialog.present(window);
}

function activate() {
    if (window) {
        window.present();
        return;
    }
    window = new Adw.ApplicationWindow({application, title: 'DevAtlas', default_width: 870, default_height: 670});
    window.connect('close-request', () => {
        if (!portalBinding)
            return false;
        window.hide();
        return true;
    });
    overlay = new Adw.ToastOverlay();
    const header = new Adw.HeaderBar();
    const settingsButton = accessible(new Gtk.Button({icon_name: 'emblem-system-symbolic',
        tooltip_text: 'Settings'}), 'Settings');
    settingsButton.connect('clicked', () => showSettings().catch(error => toast(error.message)));
    header.pack_end(settingsButton);
    if (!flatpak) {
        const timelineButton = accessible(new Gtk.Button({icon_name: 'document-open-recent-symbolic',
            tooltip_text: 'Workspace timeline'}), 'Workspace timeline');
        timelineButton.connect('clicked', () => showTimeline().catch(error => toast(error.message)));
        header.pack_end(timelineButton);
        const storageButton = accessible(new Gtk.Button({icon_name: 'drive-harddisk-symbolic',
            tooltip_text: 'Storage review'}), 'Storage review');
        storageButton.connect('clicked', () => showStorage().catch(error => toast(error.message)));
        header.pack_end(storageButton);
    }

    const surface = new Gtk.Box({
        orientation: Gtk.Orientation.VERTICAL, spacing: 12,
        margin_top: 20, margin_bottom: 18, margin_start: 24, margin_end: 24,
    });
    query = accessible(new Gtk.SearchEntry({
        placeholder_text: 'Search files, code, documents, and media',
        hexpand: true,
    }), 'Search workspace artifacts');
    query.connect('search-changed', queueSearch);
    query.connect('activate', () => {
        const row = list.get_first_child();
        if (row)
            row.grab_focus();
        else
            queueSearch();
    });
    surface.append(query);
    const filters = new Gtk.Box({spacing: 8});
    scope = searchFilter(['All workspaces'], 'Workspace', 'Limit results to an approved workspace');
    scope.set_hexpand(true);
    scope.connect('notify::selected', () => {
        const next = roots[scope.get_selected() - 1]?.id || '';
        if (next !== selectedRoot) {
            selectedRoot = next;
            remoteSearch?.set_sensitive(!selectedRoot);
            queueSearch();
        }
    });
    mode = searchFilter(modes, 'Search mode', 'Choose how to match the search query');
    kind = searchFilter(kinds, 'File type', 'Limit results to a file type');
    mode.connect('notify::selected', queueSearch);
    kind.connect('notify::selected', queueSearch);
    filters.append(scope);
    filters.append(mode);
    filters.append(kind);
    surface.append(filters);
    remoteSearch = new Gtk.CheckButton({label: 'Search enrolled SSH hosts', visible: !flatpak});
    remoteSearch.set_tooltip_text('Send search terms to enrolled hosts when searching all workspaces');
    remoteSearch.connect('toggled', queueSearch);
    surface.append(remoteSearch);
    summary = label('', {wrap: true});
    summary.add_css_class('dim-label');
    surface.append(summary);

    stack = new Gtk.Stack({vexpand: true});
    const welcome = new Adw.StatusPage({title: 'Find your workspace artifacts',
        icon_name: 'system-search-symbolic',
        description: 'Approve a folder to search its files and Git history.'});
    const add = new Gtk.Button({label: 'Manage folders', halign: Gtk.Align.CENTER});
    add.connect('clicked', () => showSettings().catch(error => toast(error.message)));
    welcome.set_child(add);
    stack.add_named(welcome, 'welcome');
    list = new Gtk.ListBox({selection_mode: Gtk.SelectionMode.NONE});
    list.add_css_class('boxed-list');
    stack.add_named(new Gtk.ScrolledWindow({child: list}), 'results');
    surface.append(stack);
    nextResults = new Gtk.Button({label: 'More results', visible: false, halign: Gtk.Align.START});
    nextResults.connect('clicked', () => search(searchCursor));
    surface.append(nextResults);
    workload = label('Connecting to the local index…', {wrap: true});
    workload.add_css_class('dim-label');
    surface.append(workload);
    const toolbar = new Adw.ToolbarView();
    toolbar.add_top_bar(header);
    toolbar.set_content(surface);
    overlay.set_child(toolbar);
    window.set_content(overlay);
    window.present();
    query.grab_focus();
    daemonReady = (async () => {
        if (!(await refresh())) {
            try {
                await startDaemon();
                for (let i = 0; i < 8; i++) {
                    if (await refresh())
                        return;
                    await new Promise(resolve => GLib.timeout_add(GLib.PRIORITY_DEFAULT, 150, () => {
                        resolve();
                        return GLib.SOURCE_REMOVE;
                    }));
                }
            } catch (error) {
                toast(error.message);
            }
        }
    })();
    GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 7, () => {
        if (window.is_visible())
            refresh();
        return GLib.SOURCE_CONTINUE;
    });
}

application.connect('activate', activate);
application.connect('startup', () => {
    const focus = new Gio.SimpleAction({name: 'focus-search'});
    focus.connect('activate', () => {
        activate();
        query.grab_focus();
    });
    application.add_action(focus);
    application.set_accels_for_action('app.focus-search', ['<Primary>k', '<Primary>l']);
    const preferences = new Gio.SimpleAction({name: 'preferences'});
    preferences.connect('activate', () => showSettings().catch(error => toast(error.message)));
    application.add_action(preferences);
    application.set_accels_for_action('app.preferences', ['<Primary>comma']);
});
application.connect('command-line', (app, command) => {
    const [, ...args] = command.get_arguments();
    app.activate();
    if (args[0] === '--query' && args.length === 2) {
        query.set_text(args[1]);
        queueSearch();
    } else if (args[0] === '--shell-hit' && args.length === 2) {
        daemonReady.then(() => request(['resolve', '--shell-only', args[1]]))
            .then(() => preview(args[1]))
            .catch(error => toast(error.message));
    } else if (args[0] === '--hit' && args.length === 2) {
        preview(args[1]);
    } else if (args[0] === '--settings' && args.length === 1) {
        showSettings().catch(error => toast(error.message));
    } else if (args[0] === '--lineage' && args.length === 2) {
        showLineage(args[1]).catch(error => toast(error.message));
    } else if (['--workspace', '--inspect'].includes(args[0]) && args.length === 2) {
        (async () => {
            await daemonReady;
            const result = await request(['inspect', '--', args[1]]);
            if (args[0] === '--inspect' && result.hits[0])
                await preview(result.hits[0].id);
            else {
                await refresh();
                selectScope(result.roots[0].id);
                query.grab_focus();
            }
        })().catch(error => toast(error.message));
    }
    return 0;
});

application.run([APP, ...ARGV]);
