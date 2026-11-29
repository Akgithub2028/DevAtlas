const vscode = require('vscode');
const fs = require('node:fs/promises');
const path = require('node:path');

async function trustedRoot() {
    const folders = vscode.workspace.workspaceFolders ?? [];
    if (!vscode.workspace.isTrusted || folders.length !== 1 || folders[0].uri.scheme !== 'file')
        throw new Error('A trusted single local workspace is required');
    return fs.realpath(folders[0].uri.fsPath);
}

function within(root, file) {
    const relative = path.relative(root, file);
    return relative && !path.isAbsolute(relative) && !relative.split(path.sep).includes('..')
        ? relative : undefined;
}

async function exportLayout() {
    const root = await trustedRoot();
    const tabs = [];
    for (const group of vscode.window.tabGroups.all) {
        if (![1, 2, 3].includes(group.viewColumn))
            continue;
        for (const tab of group.tabs) {
            if (!(tab.input instanceof vscode.TabInputText) || tab.input.uri.scheme !== 'file')
                continue;
            const relative = within(root, await fs.realpath(tab.input.uri.fsPath).catch(() => ''));
            if (!relative)
                continue;
            const editor = vscode.window.visibleTextEditors.find(editor =>
                editor.document.uri.toString() === tab.input.uri.toString() &&
                editor.viewColumn === group.viewColumn);
            tabs.push({path: relative, group: group.viewColumn, active: tab.isActive && group.isActive,
                dirty: tab.isDirty, line: editor?.selection.active.line ?? 0,
                column: editor?.selection.active.character ?? 0});
        }
    }
    if (!tabs.length || tabs.length > 24)
        throw new Error('Select a workspace with 1 to 24 supported local tabs');
    const destination = await vscode.window.showSaveDialog({
        defaultUri: vscode.Uri.file(path.join(root, 'editor-layout.json')),
        filters: {'JSON': ['json']},
    });
    if (destination?.scheme === 'file')
        await fs.writeFile(destination.fsPath, JSON.stringify({schema: 1, tabs}, null, 2), {flag: 'wx'});
}

async function reopenLayout() {
    const root = await trustedRoot();
    const [source] = await vscode.window.showOpenDialog({
        canSelectMany: false, filters: {'JSON': ['json']},
        title: 'Select a DevAtlas editor layout',
    }) ?? [];
    if (!source || source.scheme !== 'file')
        return;
    const handle = await fs.open(source.fsPath, 'r');
    let layout;
    try {
        const bytes = Buffer.alloc(64 * 1024 + 1);
        const {bytesRead} = await handle.read(bytes);
        if (bytesRead >= bytes.length)
            throw new Error('Layout exceeds size limit');
        layout = JSON.parse(bytes.subarray(0, bytesRead).toString('utf8'));
    } finally {
        await handle.close();
    }
    if (layout.schema !== 1 || !Array.isArray(layout.tabs) || layout.tabs.length > 24)
        throw new Error('Unsupported layout');
    const reviewed = [];
    for (const tab of layout.tabs) {
        if (typeof tab.path !== 'string' || tab.path.includes(':') || path.isAbsolute(tab.path) ||
                tab.path.split('/').some(part => !part || part === '..' || part.startsWith('.')) ||
                ![1, 2, 3].includes(tab.group) ||
                ![tab.line, tab.column].every(value => Number.isSafeInteger(value) && value >= 0 && value <= 1_000_000))
            throw new Error('Invalid tab path or cursor');
        const resolved = await fs.realpath(path.join(root, tab.path));
        if (!within(root, resolved) || !(await fs.stat(resolved)).isFile())
            throw new Error('Tab is outside the trusted workspace');
        reviewed.push({...tab, resolved});
    }
    const choice = await vscode.window.showInformationMessage(
        `Open ${reviewed.length} saved editor tabs in this workspace?`, {modal: true}, 'Open Tabs');
    if (choice !== 'Open Tabs')
        return;
    reviewed.sort((a, b) => Number(Boolean(a.active)) - Number(Boolean(b.active)) || a.group - b.group);
    for (const tab of reviewed) {
        const document = await vscode.workspace.openTextDocument(vscode.Uri.file(tab.resolved));
        const position = document.validatePosition(new vscode.Position(tab.line, tab.column));
        await vscode.window.showTextDocument(document, {
            viewColumn: tab.group, preserveFocus: !tab.active, preview: false,
            selection: new vscode.Range(position, position),
        });
    }
}

function activate(context) {
    for (const [name, handler] of [['exportLayout', exportLayout], ['openLayout', reopenLayout]]) {
        context.subscriptions.push(vscode.commands.registerCommand(`devatlas.${name}`, async () => {
            try {
                await handler();
            } catch (error) {
                await vscode.window.showErrorMessage(`DevAtlas: ${error.message}`);
            }
        }));
    }
}

module.exports = {activate};
