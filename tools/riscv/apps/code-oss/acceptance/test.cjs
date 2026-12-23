const assert = require("node:assert/strict");
const fs = require("node:fs");
const vscode = require("vscode");

const savedTest = "\n#[test]\nfn returns_answer() { assert_eq!(answer(), 42); }\n";

async function saveAndTest(doc, root) {
    const edit = new vscode.WorkspaceEdit();
    edit.insert(doc.uri, doc.positionAt(doc.getText().length), savedTest);
    assert.equal(await vscode.workspace.applyEdit(edit), true);
    assert.equal(await doc.save(), true);
    assert.ok(fs.readFileSync(doc.uri.fsPath, "utf8").endsWith(savedTest));
    const terminal = vscode.window.createTerminal({ name: "Megrez Cargo test", cwd: root });
    try {
        terminal.show(true);
        terminal.sendText("cargo test --offline > .cargo-test-output 2>&1; echo $? > .cargo-test-result");
        const result = vscode.Uri.joinPath(root, ".cargo-test-result").fsPath;
        for (let i = 0; i < 180; i++) {
            if (fs.existsSync(result) && fs.readFileSync(result, "utf8").trim() !== "") {
                assert.equal(fs.readFileSync(result, "utf8").trim(), "0");
                const output = fs.readFileSync(vscode.Uri.joinPath(root, ".cargo-test-output").fsPath, "utf8");
                assert.ok(output.includes("returns_answer ... ok"));
                return;
            }
            await new Promise(resolve => setTimeout(resolve, 500));
        }
        throw new Error("No result from the integrated terminal");
    } finally {
        terminal.dispose();
    }
}

async function run() {
    console.log("MEGREZ_TEST_ENV", JSON.stringify({trusted:vscode.workspace.isTrusted,
        extensions:vscode.extensions.all.map(e => e.id).filter(id=>id.includes("rust")||id.includes("megrez")),
        cwd:vscode.workspace.workspaceFolders[0]?.uri.fsPath,app:vscode.env.appName}));
    const ext = vscode.extensions.getExtension("rust-lang.rust-analyzer");
    assert.equal(ext?.packageJSON.version, "0.3.2228");
    const root = vscode.workspace.workspaceFolders[0].uri;
    const doc = await vscode.workspace.openTextDocument(vscode.Uri.joinPath(root, "src/main.rs"));
    await vscode.window.showTextDocument(doc);
    if (process.env.MEGREZ_EDITOR_PHASE === "reopen") {
        assert.equal(doc.isDirty, false);
        assert.equal(doc.getText(), fs.readFileSync(doc.uri.fsPath, "utf8"));
        assert.ok(doc.getText().endsWith(savedTest));
        fs.writeFileSync(process.env.MEGREZ_EDITOR_RESULT, JSON.stringify({
            reopened: true, file: doc.uri.fsPath, appRoot: vscode.env.appRoot,
        }));
        return;
    }
    assert.equal(vscode.workspace.getConfiguration("rust-analyzer").get("server.path"),
        "/data/apps/megrez-rust-1.85.1/bin/rust-analyzer");
    await ext.activate();
    assert.equal(ext.isActive, true);
    const use = doc.lineAt(1).text.indexOf("answer") + 2;
    const deadline = Date.now() + 90000;
    let lastError;
    const navFile = require("node:path").join(require("node:path").dirname(process.env.MEGREZ_EDITOR_RESULT), "navigation.jsonl");
    const nav = (event, data) => fs.appendFileSync(navFile, JSON.stringify({time:Date.now(),event,...data})+"\n");
    let resolved = false;
    while (!resolved && Date.now() < deadline) {
        try {
            const locations = await vscode.commands.executeCommand("vscode.executeDefinitionProvider",
                doc.uri, new vscode.Position(1, use));
            for (const loc of locations || []) {
                const uri = loc.targetUri || loc.uri;
                const range = loc.targetSelectionRange || loc.range;
                if (uri.toString() === doc.uri.toString() && range.start.line === 0) {
                    nav("provider", {uri:uri.toString(),line:range.start.line,character:range.start.character});
                    resolved = true;
                    break;
                }
            }
        } catch (err) { lastError = err; }
        await new Promise(resolve => setTimeout(resolve, 750));
    }
    if (!resolved) throw new Error("Native editor failed to resolve answer() to line 1; " + (lastError || "no location"));
    const source = new vscode.Position(1, use);
    let previous = "";
    const snapshot = (event) => {
        const a = vscode.window.activeTextEditor;
        const data = {uri:a?.document.uri.toString(),line:a?.selection.active.line,character:a?.selection.active.character};
        const encoded=JSON.stringify(data);
        if (encoded !== previous) { nav(event,data); previous=encoded; }
        return data;
    };
    const sourceRange = new vscode.Range(source,source);
    const listener = vscode.window.onDidChangeTextEditorSelection(() => snapshot("selection"));
    const activeListener = vscode.window.onDidChangeActiveTextEditor(() => snapshot("active"));
    let destination;
    try {
        await vscode.window.showTextDocument(doc,{selection:sourceRange,preserveFocus:false,preview:false,viewColumn:vscode.ViewColumn.One});
        const ready=Date.now()+45000;
        let pos;
        do {
            pos=snapshot("source-poll");
            if(pos.uri===doc.uri.toString() && pos.line===source.line && pos.character===source.character)break;
            await new Promise(r=>setTimeout(r,150));
        } while(Date.now()<ready);
        assert.equal(pos.uri,doc.uri.toString());
        assert.equal(pos.line,source.line);
        assert.equal(pos.character,source.character);
        nav("command",{from:pos,command:"editor.action.revealDefinition"});
        await vscode.commands.executeCommand("editor.action.revealDefinition");
        const end=Date.now()+60000;
        do {
            const a=snapshot("destination-poll");
            if(a.uri===doc.uri.toString() && a.line===0){destination=new vscode.Position(a.line,a.character);break;}
            await new Promise(r=>setTimeout(r,150));
        } while(Date.now()<end);
        assert.ok(destination,"F12 command did not move the cursor to the definition");
    } finally { listener.dispose(); activeListener.dispose(); }
    await saveAndTest(doc, root);
    const proof = { extension: ext.id, version: ext.packageJSON.version, active: ext.isActive,
        workspaceTrusted: vscode.workspace.isTrusted, editor: vscode.env.appName, versionCode: vscode.version, appRoot: vscode.env.appRoot, upstreamCommit: JSON.parse(fs.readFileSync(require("node:path").join(vscode.env.appRoot, "product.json"))).commit,
        platform: process.platform, architecture: process.arch, fromLine: 2, definitionCursorLine: destination.line + 1,
        definition: "src/main.rs:1", saved: true, terminalCargoTest: "1 passed" };
    assert.equal(proof.architecture, "riscv64");
    fs.writeFileSync(process.env.MEGREZ_EDITOR_RESULT, JSON.stringify(proof, null, 2));
}
exports.run = run;

exports.activate = async () => {
    try { await run(); } catch (err) {
        console.error(err);
        fs.writeFileSync(process.env.MEGREZ_EDITOR_RESULT + ".error", String(err.stack || err));
    } finally {
        await vscode.commands.executeCommand("workbench.action.quit");
    }
};
