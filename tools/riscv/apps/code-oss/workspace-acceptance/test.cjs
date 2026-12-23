// SPDX-License-Identifier: MPL-2.0
const vscode = require("vscode");
const assert = require("node:assert/strict");
const cp = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const session = path.dirname(process.env.MEGREZ_EDITOR_RESULT);
const log = data => fs.appendFileSync(path.join(session, "events.jsonl"),
    JSON.stringify({ms: Date.now(), ...data})+"\n");
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function waitFor(name, check, ms = 75000) {
    const end = Date.now() + ms;
    while (Date.now() < end) {
        const result = await check();
        if (result) return result;
        await sleep(250);
    }
    throw new Error("Timeout waiting for " + name);
}

async function replace(doc, text) {
    assert.equal(doc.isDirty, false);
    log({event:"replacing", file:doc.uri.fsPath,version:doc.version});
    const file = doc.uri.fsPath;
    assert.equal(fs.readFileSync(file, "utf8"),doc.getText());
    const version = doc.version;
    let changed = 0;
    const listener = vscode.workspace.onDidChangeTextDocument(e => {
        if (e.document === doc && e.contentChanges.length) changed++;
    });
    try {
        // Use an independent process to reproduce a formatter's atomic save.
        cp.execFileSync("/usr/bin/python3", ["-IBc", [
            "import os,sys,tempfile",
            "with tempfile.NamedTemporaryFile('w',dir=os.path.dirname(sys.argv[1]),delete=False) as f:",
            " f.write(sys.argv[2]); f.flush(); os.fsync(f.fileno())",
            "os.replace(f.name,sys.argv[1])",
        ].join("\n"), file, text], {timeout:45000});
        await waitFor("file watcher", () => changed && !doc.isDirty && doc.getText()===text, 90000);
        assert.ok(!doc.isClosed && doc.version>version);
        assert.strictEqual(vscode.window.activeTextEditor.document, doc);
        log({event:"reload",file,changed,version:doc.version,text});
    } finally {
        listener.dispose();
    }
}

// An external rename sends a file change, not an editor save. Exercise
// rust-analyzer's check-on-save in the active document separately.
async function saveLine(doc, line) {
    const editor = vscode.window.activeTextEditor;
    assert.strictEqual(editor.document, doc);
    assert.equal(doc.isDirty, false);
    assert.equal(fs.readFileSync(doc.uri.fsPath,"utf8"),doc.getText());
    const edited = await editor.edit(edit => edit.replace(doc.lineAt(1).range, line));
    assert.ok(edited && doc.isDirty && doc.lineAt(1).text === line);
    assert.ok(await doc.save());
    assert.ok(!doc.isDirty && !doc.isClosed);
    assert.strictEqual(vscode.window.activeTextEditor.document, doc);
    assert.equal(fs.readFileSync(doc.uri.fsPath,"utf8"),doc.getText());
    log({event:"saved",file:doc.uri.fsPath,line,version:doc.version});
}

function build(root, expected, fresh) {
    const target = path.join(process.env.CARGO_TARGET_DIR, "checked");
    const cargo = "/data/apps/megrez-rust-1.85.1/bin/cargo";
    fs.accessSync(cargo,fs.constants.X_OK);
    log({event:"build",cargo,expected,fresh,target});
    const output = cp.execFileSync(cargo, ["build","--workspace","--offline",
        "--message-format=json","--target-dir",target], {cwd:root,encoding:"utf8",timeout:150000});
    const items = output.trim().split("\n").map(row=>JSON.parse(row));
    fs.appendFileSync(path.join(session,"builds.jsonl"),output);
    const artifacts = items.filter(i=>i.reason==="compiler-artifact");
    assert.ok(items.some(i=>i.reason==="build-finished" && i.success===true));
    assert.deepEqual(artifacts.map(i=>i.target.name).sort(),["night_cli","night_lib"]);
    for (const artifact of artifacts) assert.equal(artifact.fresh,fresh);
    const binary = artifacts.find(i=>i.target.name==="night_cli").executable;
    assert.equal(binary,path.join(target,"debug","night_cli"));
    const result = cp.execFileSync(binary,[],{timeout:5000,encoding:"utf8"}).trim();
    assert.equal(result,String(expected));
    log({event:"cargo",fresh,result,targets:artifacts.map(i=>i.target.name)});
}

async function run() {
    const root = vscode.workspace.workspaceFolders[0].uri.fsPath;
    assert.equal(root,path.join(session,"project"));
    assert.ok(vscode.workspace.isTrusted);
    const extension = vscode.extensions.getExtension("rust-lang.rust-analyzer");
    assert.equal(extension?.packageJSON.version,"0.3.2228");
    const source = await vscode.workspace.openTextDocument(path.join(root,"cli/src/main.rs"));
    await vscode.window.showTextDocument(source);
    await extension.activate();
    assert.equal(vscode.version,"1.143.0");
    assert.equal(vscode.env.appName,"Code - OSS");
    assert.equal(process.arch,"riscv64");
    assert.equal(extension.isActive,true);
    log({event:"activated",root,version:vscode.version,appRoot:vscode.env.appRoot});
    const pos = new vscode.Position(1,source.lineAt(1).text.indexOf("answer")+2);
    const library = path.join(root,"lib/src/lib.rs");
    const target = await waitFor("cross-crate definition", async () => {
        const entries = await vscode.commands.executeCommand("vscode.executeDefinitionProvider", source.uri, pos);
        return entries?.find(entry => {
            const range = entry.targetSelectionRange || entry.range;
            return (entry.uri || entry.targetUri).fsPath === library && range.start.line === 0;
        });
    }, 240000);
    const range = target.targetSelectionRange || target.range;
    log({event:"provider", library, line:range.start.line, column:range.start.character});

    // Wait for the source selection before following the language server's
    // result. Command focus can move away from the editor during startup.
    await vscode.window.showTextDocument(source, {
        selection: new vscode.Range(pos, pos),
        preserveFocus: false, preview: false, viewColumn: vscode.ViewColumn.One,
    });
    let previous;
    function active() {
        const editor = vscode.window.activeTextEditor;
        if (!editor) return;
        const point = editor.selection.active;
        const key = editor.document.uri.fsPath + ":" + point.line + ":" + point.character;
        if (key !== previous) {
            log({event:"cursor", position:key});
            previous = key;
        }
        return editor;
    }
    await waitFor("source position", () => {
        const e = active();
        return e?.document === source && e.selection.active.isEqual(pos);
    });
    const uri = target.uri || target.targetUri;
    assert.equal(uri.scheme,"file");
    log({event:"navigate",method:"showTextDocument",destination:uri.fsPath,range});
    await vscode.window.showTextDocument(uri, {
        selection:range, preserveFocus:false, preview:false, viewColumn:vscode.ViewColumn.One,
    });
    const doc = await waitFor("editor navigation", () => {
        const e = active();
        if (e?.document.uri.fsPath === library && range.contains(e.selection.active) && e.selection.active.line === 0) return e.document;
    }, 120000);
    log({event:"definition",from:source.uri.fsPath,to:doc.uri.fsPath,fromLine:2,toLine:1});
    const original = doc.getText();
    assert.equal(original,"pub fn answer() -> i32 {\n    42\n}\n");
    build(root,42,false);
    build(root,42,true);
    const fixed=original.replace("42","43");
    await replace(doc,fixed);
    build(root,43,false);
    const errors=()=>vscode.languages.getDiagnostics(doc.uri).filter(d=>d.severity===vscode.DiagnosticSeverity.Error);
    assert.equal(errors().length,0);
    const observer = vscode.languages.onDidChangeDiagnostics(event => {
        if (event.uris.some(u => u.fsPath === library)) {
            log({event:"errors",errors:errors().map(d=>[d.source,d.message,d.range])});
        }
    });
    await saveLine(doc,'    "wrong"');
    const diag = await waitFor("rust-analyzer type error", () =>
        errors().find(d=>d.range.contains(new vscode.Position(1,5)) &&
            /rust-analyzer|rustc/.test(d.source||"") && /mismatch|expected.*i32/i.test(d.message)));
    log({event:"diagnostic",file:doc.uri.fsPath,source:diag.source,range:diag.range,message:diag.message,code:diag.code});
    await saveLine(doc,"    43");
    assert.equal(doc.getText(),fixed);
    await waitFor("diagnostic removal",()=>errors().length===0);
    await sleep(1200);
    assert.equal(errors().length,0);
    observer.dispose();
    log({event:"clear",file:doc.uri.fsPath});
    const term=vscode.window.createTerminal({name:"Megrez workspace test",cwd:root});
    try {
        term.show(true);
        term.sendText('cargo test -j1 --offline --workspace > ../tests.log 2>&1; echo $? > ../tests.rc');
        const file=path.join(session,"tests.rc");
        await waitFor("terminal test",()=>fs.existsSync(file)&&fs.statSync(file).size,150000);
        assert.equal(fs.readFileSync(file,"utf8").trim(),"0");
        assert.match(fs.readFileSync(path.join(session,"tests.log"),"utf8"),/test answer_is_43 \.\.\. ok/);
    } finally {
        term.dispose();
    }
    assert.equal(fs.readFileSync(library,"utf8"),fixed);
    assert.equal(errors().length,0);
    log({event:"terminal",test:"answer_is_43",exit:0});
    fs.writeFileSync(process.env.MEGREZ_EDITOR_RESULT,"WORKSPACE_OK\n");
}

exports.activate=async()=>{
    try { await run(); }
    catch(err) { fs.writeFileSync(process.env.MEGREZ_EDITOR_RESULT+".error",String(err.stack||err)); }
    finally { await vscode.commands.executeCommand("workbench.action.quit"); }
};
