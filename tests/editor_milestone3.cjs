/* Exercise the VS Code bridge's trust boundary, path policy, and tab layout. */
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const Module = require('node:module');

async function main() {
    const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'devatlas-editor-'));
    try {
        const workspace = path.join(directory, 'workspace');
        await fs.mkdir(workspace);
        const doc = path.join(workspace, 'source.py');
        await fs.writeFile(doc, 'def fixture():\n    return 1\n');
        const manifest = require('../adapters/vscode/package.json');
        assert.equal(manifest.capabilities.untrustedWorkspaces.supported, false);
        assert.deepEqual(manifest.contributes.commands.map(command => command.command),
            ['devatlas.exportLayout', 'devatlas.openLayout']);
        const layoutPath = path.join(directory, 'layout.json');
        await fs.writeFile(layoutPath, JSON.stringify({schema:1,tabs:[
            {path:'source.py',group:2,active:true,dirty:false,line:1,column:4},
        ]}));
        const commands = new Map();
        const shown = [];
        const errors = [];
        let pickers = 0;
        let executedCommands = 0;
        const uri = file => ({scheme:'file',fsPath:file});
        const api = {
            commands:{registerCommand(name, callback) { commands.set(name, callback); return {dispose() {}}; },
                executeCommand() { executedCommands++; }},
            workspace:{isTrusted:false,workspaceFolders:[{uri:uri(workspace)}],
                async openTextDocument(file) { return {file,validatePosition(position) {return position;}}; }},
            window:{
                async showOpenDialog() { pickers++; return [uri(layoutPath)]; },
                async showInformationMessage() { return 'Open Tabs'; },
                async showTextDocument(document, options) { shown.push({document,options}); },
                async showErrorMessage(message) { errors.push(message); },
            },
            Position:class { constructor(line,column) { Object.assign(this, {line,column}); }},
            Range:class { constructor(start,end) { Object.assign(this, {start,end}); }},
            Uri:{file:uri},
        };
        const load = Module._load;
        Module._load = function (name, ...args) {
            return name === 'vscode' ? api : load.call(this,name,...args);
        };
        try {
            require('../adapters/vscode/extension.js').activate({subscriptions:[]});
        } finally {
            Module._load = load;
        }
        const open = commands.get('devatlas.openLayout');
        await open();
        assert.equal(pickers,0);
        assert.match(errors.pop(),/trusted single local workspace/);
        api.workspace.isTrusted = true;
        await open();
        assert.equal(shown.length,1);
        assert.equal(shown[0].document.file.fsPath,doc);
        assert.equal(shown[0].options.viewColumn,2);
        assert.equal(shown[0].options.selection.start.line,1);
        assert.equal(shown[0].options.selection.start.column,4);
        assert.equal(executedCommands,0);
        await fs.writeFile(layoutPath, JSON.stringify({schema:1,tabs:[
            {path:'../outside.py',group:1,active:true,dirty:false,line:0,column:0},
        ]}));
        await open();
        assert.equal(shown.length,1);
        assert.match(errors.pop(),/Invalid tab path/);
        console.log('Editor bridge blocked untrusted workspaces and reopened the approved group and selection without invoking tasks');
    } finally {
        await fs.rm(directory,{recursive:true,force:true});
    }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
