import assert from "node:assert/strict";
import { existsSync, unlinkSync, writeFileSync } from "node:fs";
import { mkdtemp, readFile, stat } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

const extensionRoot = path.join(__dirname, "..", "..");

import {
  definitionsOf,
  dependencySearchBases,
  functionDefinitionsIn,
  identifierAt,
  LEXER_WORDS,
  projectRootFor,
  resolveImportPath,
  type TextFiles,
} from "../definitions";
import { materializeSource } from "../materialize";
import { scanSalLine } from "../syntaxScan";
import {
  byteRangeOfSelection,
  checkFile,
  checkStyle,
  fixStyle,
  formatFile,
  parseSalWarningStderr,
  bundledToolchainDir,
  resolveBinaryPath,
  styleFixEdits,
  type ProcessResult,
  type ProcessRunner,
  spanToRange,
} from "../protocol";

const text = "fn main()\n";

function parseError(): ProcessResult {
  return {
    stdout: "",
    stderr:
      JSON.stringify({
        code: "E_PARSE",
        message: "unexpected end",
        span: { start: 3, end: 7, line: 1, col: 4 },
        hint: "cierra el paréntesis",
      }) + "\nnot json\n",
    exitCode: 1,
    notFound: false,
  };
}

test("W_DEPRECATED con check exit 0 se muestra como aviso", async () => {
  const filePath = "/tmp/main.sal";
  const run: ProcessRunner = async () => ({
    stdout: "",
    stderr: `warning[W_DEPRECATED]: \`old\` is deprecated: use new (${filePath}:2:5)\n`,
    exitCode: 0,
    notFound: false,
  });
  const text = "fn old() -> Int\n    old()\n";
  const outcome = await checkFile({
    command: "sal",
    filePath,
    cwd: "/tmp",
    text,
    run,
  });
  assert.equal(outcome.diagnostics.length, 1);
  assert.equal(outcome.diagnostics[0].code, "W_DEPRECATED");
  assert.equal(outcome.diagnostics[0].severity, "warning");
  assert.equal(outcome.diagnostics[0].range.startLine, 1);
  assert.equal(outcome.diagnostics[0].range.startCharacter, 4);
});

test("parseSalWarningStderr extrae path y columna", () => {
  const parsed = parseSalWarningStderr(
    "warning[W_DEPRECATED]: msg (/proj/a.sal:3:7)\n",
  );
  assert.equal(parsed.length, 1);
  assert.equal(parsed[0].path, "/proj/a.sal");
  assert.equal(parsed[0].line, 3);
  assert.equal(parsed[0].col, 7);
});

test("E_PARSE del doble cae en el span de bytes", async () => {
  const calls: string[][] = [];
  const run: ProcessRunner = async (command, args) => {
    calls.push([command, ...args]);
    return parseError();
  };
  const outcome = await checkFile({
    command: "sal",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text,
    run,
  });
  assert.equal(outcome.missingCompiler, false);
  assert.equal(outcome.diagnostics.length, 1);
  const diag = outcome.diagnostics[0];
  assert.equal(diag.code, "E_PARSE");
  assert.equal(diag.message, "unexpected end");
  assert.equal(diag.hint, "cierra el paréntesis");
  assert.deepEqual(diag.range, {
    startLine: 0,
    startCharacter: 3,
    endLine: 0,
    endCharacter: 7,
  });
  assert.equal(diag.range.startLine, 1 - 1);
  assert.equal(diag.range.startCharacter, 4 - 1);
  assert.deepEqual(calls, [["sal", "check", "/tmp/main.sal", "--error-format", "json"]]);
});

test("E_TYPE de concatenación nominal cae en el span con hint", async () => {
  const run: ProcessRunner = async () => ({
    stdout: "",
    stderr:
      JSON.stringify({
        code: "E_TYPE",
        message: "string concatenation requires a String on the right",
        span: { start: 4, end: 5, line: 1, col: 5 },
        hint: "use str_from_int(...) or int_to_str(...)",
      }) + "\n",
    exitCode: 1,
    notFound: false,
  });
  const src = "a + 1\n";
  const outcome = await checkFile({
    command: "sal",
    filePath: "/tmp/plus.sal",
    cwd: "/tmp",
    text: src,
    run,
  });
  assert.equal(outcome.diagnostics.length, 1);
  const diag = outcome.diagnostics[0];
  assert.equal(diag.code, "E_TYPE");
  assert.match(diag.message, /String on the right/);
  assert.equal(diag.hint, "use str_from_int(...) or int_to_str(...)");
  assert.deepEqual(diag.range, {
    startLine: 0,
    startCharacter: 4,
    endLine: 0,
    endCharacter: 5,
  });
});

test("un carácter multibyte ocupa sus bytes y sus unidades UTF-16", () => {
  const cafe = spanToRange("café", { start: 3, end: 5, line: 1, col: 4 });
  assert.deepEqual(cafe, {
    startLine: 0,
    startCharacter: 3,
    endLine: 0,
    endCharacter: 4,
  });
  const emoji = spanToRange("fn 😀", { start: 3, end: 7, line: 1, col: 4 });
  assert.deepEqual(emoji, {
    startLine: 0,
    startCharacter: 3,
    endLine: 0,
    endCharacter: 5,
  });
});

test("sal fmt solo sustituye el buffer si sale 0", async () => {
  const canonical = "fn main() -> Int\n    42\n";
  const ok = await formatFile({
    command: "sal",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    run: async () => ({
      stdout: canonical,
      stderr: "",
      exitCode: 0,
      notFound: false,
    }),
  });
  assert.equal(ok.text, canonical);
  assert.equal(ok.missingCompiler, false);

  const failed = await formatFile({
    command: "sal",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    run: async () => ({
      stdout: "borrado",
      stderr: "parse",
      exitCode: 1,
      notFound: false,
    }),
  });
  assert.equal(failed.text, null);
});

test("un binario ausente no inventa un código E_*", async () => {
  const missing: ProcessResult = {
    stdout: "",
    stderr: "",
    exitCode: null,
    notFound: true,
  };
  const outcome = await checkFile({
    command: "sal",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text,
    run: async () => missing,
  });
  assert.equal(outcome.missingCompiler, true);
  assert.deepEqual(outcome.diagnostics, []);
});

test("standard check ofrece el reemplazo del quick fix", async () => {
  const source = "fn main() -> String ! alloc\n    strdup(\"hi\")\n";
  const calls: string[][] = [];
  const outcome = await checkStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text: source,
    run: async (command, args) => {
      calls.push([command, ...args]);
      return {
        stdout: "",
        stderr:
          JSON.stringify({
            code: "Style/DupString",
            message: "use d\"…\" instead of strdup(\"…\")",
            span: { start: source.indexOf("strdup"), end: source.indexOf("strdup") + "strdup(\"hi\")".length, line: 2, col: 5 },
            fix: "d\"hi\"",
          }) + "\n",
        exitCode: 1,
        notFound: false,
      };
    },
  });
  assert.equal(outcome.missingCompiler, false);
  assert.equal(outcome.diagnostics.length, 1);
  const diag = outcome.diagnostics[0];
  assert.equal(diag.code, "Style/DupString");
  assert.equal(diag.severity, "warning");
  assert.equal(diag.fix, "d\"hi\"");
  const start = source.indexOf("strdup");
  const end = start + "strdup(\"hi\")".length;
  assert.deepEqual(
    diag.range,
    spanToRange(source, { start, end, line: 2, col: 5 }),
  );
  const edits = styleFixEdits(outcome.diagnostics);
  assert.equal(edits.length, 1);
  assert.equal(edits[0].replacement, "d\"hi\"");
  assert.equal(edits[0].title, diag.message);
  assert.deepEqual(calls, [["standard", "check", "/tmp/main.sal", "--error-format", "json"]]);
});

test("standard sin JSON sigue subrayando y no ofrece reemplazo", async () => {
  const source = "fn main() -> Int ! alloc\n    strdup(\"a\")\n";
  const outcome = await checkStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text: source,
    run: async () => ({
      stdout: "",
      stderr: "/tmp/main.sal:2:5: Style/DupString: use d\"…\"\n",
      exitCode: 1,
      notFound: false,
    }),
  });
  assert.equal(outcome.diagnostics.length, 1);
  assert.equal(outcome.diagnostics[0].fix, null);
  assert.equal(styleFixEdits(outcome.diagnostics).length, 0);
  assert.equal(outcome.diagnostics[0].range.startCharacter, 4);
});

test("un standard que no arranca deja el error en el primer renglón", async () => {
  const outcome = await checkStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text: "fn main() -> Int\n    0\n",
    run: async () => ({
      stdout: "",
      stderr: "error[E_INTERNAL]: linker command failed\nclang: error: linker command failed\n",
      exitCode: 1,
      notFound: false,
    }),
  });
  assert.equal(outcome.diagnostics.length, 1);
  assert.equal(outcome.diagnostics[0].code, "standard");
  assert.equal(outcome.diagnostics[0].message, "error[E_INTERNAL]: linker command failed");
  assert.equal(outcome.diagnostics[0].fix, null);
});

test("resolveBinaryPath prefiere release del workspace", () => {
  const repo = path.join(extensionRoot, "..", "..");
  const releaseSal = path.join(repo, "target", "release", "sal");
  const debugSal = path.join(repo, "target", "debug", "sal");
  const sal = resolveBinaryPath(undefined, "sal", repo);
  if (existsSync(releaseSal)) {
    assert.equal(sal, releaseSal);
  } else if (existsSync(debugSal)) {
    assert.equal(sal, debugSal);
  } else {
    assert.equal(sal, "sal");
  }
  assert.equal(resolveBinaryPath("/opt/sal", "sal", repo), "/opt/sal");
  assert.equal(resolveBinaryPath(undefined, "sal", "/tmp/nowhere"), "sal");
});

test("resolveBinaryPath usa binarios empaquetados sin workspace", () => {
  const bundled = bundledToolchainDir(extensionRoot);
  const salPath = path.join(bundled, "sal");
  const hadBundled = existsSync(salPath);
  if (!hadBundled) {
    writeFileSync(salPath, "", { mode: 0o755 });
  }
  try {
    assert.equal(resolveBinaryPath(undefined, "sal", undefined, bundled), salPath);
  } finally {
    if (!hadBundled) {
      unlinkSync(salPath);
    }
  }
});

test("standard ausente no inventa un aviso", async () => {
  const outcome = await checkStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    text,
    run: async () => ({
      stdout: "",
      stderr: "",
      exitCode: null,
      notFound: true,
    }),
  });
  assert.equal(outcome.missingCompiler, true);
  assert.deepEqual(outcome.diagnostics, []);
});

test("standard fix devuelve el texto reescrito si sale 0 o 1", async () => {
  const fixed = "fn main() -> Int ! alloc\n    d\"a\"\n";
  const ok = await fixStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    run: async (_command, args) => {
      assert.deepEqual(args, ["fix", "/tmp/main.sal"]);
      return { stdout: "", stderr: "", exitCode: 0, notFound: false };
    },
    readText: async () => fixed,
  });
  assert.equal(ok.missingStandard, false);
  assert.equal(ok.text, fixed);

  const remaining = await fixStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    run: async () => ({
      stdout: "",
      stderr: "/tmp/main.sal:1:1: Style/Elsif: ambiguous\n",
      exitCode: 1,
      notFound: false,
    }),
    readText: async () => fixed,
  });
  assert.equal(remaining.text, fixed);

  const lex = await fixStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    run: async () => ({
      stdout: "",
      stderr: "lex error\n",
      exitCode: 2,
      notFound: false,
    }),
    readText: async () => "no debe leerse",
  });
  assert.equal(lex.text, null);
  assert.equal(lex.missingStandard, false);

  const ranged = await fixStyle({
    command: "standard",
    filePath: "/tmp/main.sal",
    cwd: "/tmp",
    range: { start: 4, end: 9 },
    run: async (_command, args) => {
      assert.deepEqual(args, ["fix", "/tmp/main.sal", "--start", "4", "--end", "9"]);
      return { stdout: "", stderr: "", exitCode: 0, notFound: false };
    },
    readText: async () => fixed,
  });
  assert.equal(ranged.text, fixed);
});

test("una selección no vacía es un intervalo de bytes UTF-8", () => {
  const src = "fn main() -> String ! alloc\n    strdup(\"a\")\n    strdup(\"ñ\")\n";
  const token = "strdup(\"ñ\")";
  const startChar = 4;
  const endChar = startChar + [...token].length;
  const range = byteRangeOfSelection(src, 2, startChar, 2, endChar);
  assert.ok(range);
  assert.equal(
    Buffer.from(src, "utf8").subarray(range.start, range.end).toString("utf8"),
    token,
  );
  assert.equal(byteRangeOfSelection(src, 1, 0, 1, 0), null);
});

test("el temporal del buffer sucio se borra", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "sal-editor-"));
  const held = await materializeSource({
    directory: dir,
    savedPath: path.join(dir, "main.sal"),
    dirty: true,
    text: "fn main() -> Int\n    0\n",
  });
  assert.equal(await readFile(held.path, "utf8"), "fn main() -> Int\n    0\n");
  assert.equal(path.dirname(held.path), dir);
  await held.cleanup();
  await assert.rejects(() => stat(held.path));
});

test("Standard Fix está en el menú contextual de un .sal", async () => {
  const manifest = JSON.parse(
    await readFile(path.join(extensionRoot, "package.json"), "utf8"),
  ) as {
    contributes: {
      menus: Record<string, { command: string; when: string }[]>;
    };
  };
  const menus: Record<string, string> = {
    "editor/context": "editorLangId == sal",
    "editor/title/context": "resourceLangId == sal",
    "explorer/context": "resourceLangId == sal",
  };
  for (const [menu, when] of Object.entries(menus)) {
    const hit = manifest.contributes.menus[menu]?.find(
      (entry) => entry.command === "sal.standardFix",
    );
    assert.ok(hit, menu);
    assert.equal(hit.when, when);
  }
});

test("los .sal usan el icono de sal", async () => {
  const manifest = JSON.parse(
    await readFile(path.join(extensionRoot, "package.json"), "utf8"),
  ) as {
    icon: string;
    contributes: { languages: { extensions: string[]; icon: { light: string; dark: string } }[] };
  };
  const language = manifest.contributes.languages[0];
  assert.deepEqual(language.extensions, [".sal"]);
  assert.equal(language.icon.light, "./icons/sal.svg");
  assert.equal(language.icon.dark, "./icons/sal.svg");
  assert.equal(manifest.icon, "icons/sal.png");
  const contributes = manifest.contributes as unknown as {
    commands: { command: string }[];
    configuration: { properties: Record<string, { default: string }> };
  };
  assert.ok(contributes.commands.some((cmd) => cmd.command === "sal.standardFix"));
  assert.equal(contributes.configuration.properties["sal.standardPath"].default, "");
  assert.equal(contributes.configuration.properties["sal.compilerPath"].default, "");
  const svg = await readFile(path.join(extensionRoot, "icons", "sal.svg"), "utf8");
  assert.match(svg, /<svg/);
  const png = await stat(path.join(extensionRoot, "icons", "sal.png"));
  assert.ok(png.size > 0);
});

test("la gramática colorea las palabras del lexer", async () => {
  const grammar = JSON.parse(
    await readFile(path.join(extensionRoot, "syntaxes", "sal.tmLanguage.json"), "utf8"),
  ) as {
    repository: {
      keyword: { match: string };
      constant: { match: string };
      comment: { match: string };
      dstring: { begin: string };
      fstring: { begin: string };
      "type-builtin": { match: string };
      "type-name": { match: string };
      "module-const": { name: string; match: string };
      tensor: { match: string };
      attribute: { match: string };
      lifetime: { name: string; match: string };
      contextual: { match: string };
      functionDef: { captures: { "2": { name: string } } };
      "function-def": { captures: { "2": { name: string } } };
      "fstring-content": { patterns: { name: string }[] };
    };
  };
  const colored = new Set([
    ...alternation(grammar.repository.keyword.match),
    ...alternation(grammar.repository.constant.match),
  ]);
  assert.deepEqual(colored, new Set(LEXER_WORDS));
  assert.match(grammar.repository.comment.match, /#/);
  assert.match(grammar.repository.dstring.begin, /d\\?"/);
  assert.match(grammar.repository.fstring.begin, /f\\?"/);
  assert.ok(
    grammar.repository["fstring-content"].patterns.some((pat) => pat.name === "meta.interpolation.sal"),
  );
  assert.equal(
    grammar.repository["function-def"].captures["2"].name,
    "entity.name.function.sal",
  );
  for (const word of ["Tensor", "List", "Dict", "Int", "Float", "Bool", "String", "Unit", "F32", "F16", "BF16", "I8", "any"]) {
    assert.ok(grammar.repository["type-builtin"].match.includes(word), word);
  }
  assert.match(grammar.repository["type-name"].match, /\[A-Z\]/);
  assert.equal(grammar.repository["module-const"].name, "constant.other.sal");
  assert.match(grammar.repository["module-const"].match, /\[A-Z\]\[A-Z0-9_\]/);
  assert.match(grammar.repository.tensor.match, /tensor/);
  const language = JSON.parse(
    await readFile(path.join(extensionRoot, "language-configuration.json"), "utf8"),
  ) as {
    comments: { lineComment: string };
    wordPattern: string;
    indentationRules: { increaseIndentPattern: string };
    onEnterRules: { beforeText: string }[];
  };
  assert.equal(language.comments.lineComment, "#");
  assert.match(language.wordPattern, /A-Za-z_/);
  const headers = language.onEnterRules.map((rule) => rule.beforeText).join("\n");
  for (const word of ["fn", "method", "static", "init", "protocol", "if", "elsif", "while", "match", "on", "struct", "enum"]) {
    assert.match(headers, new RegExp(word));
  }
  for (const attr of ["frozen", "stack", "no_heap", "arena", "layout", "deprecated"]) {
    assert.ok(grammar.repository.attribute.match.includes(attr), attr);
  }
  assert.equal(grammar.repository.lifetime.name, "variable.language.lifetime.sal");
  assert.match(grammar.repository.lifetime.match, /'/);
  for (const word of ["mut", "self", "protocol", "impl"]) {
    assert.ok(grammar.repository.contextual.match.includes(word), word);
  }
  assert.match(headers, /else\\s/);
  assert.match(headers, /=>/);
  assert.match(language.indentationRules.increaseIndentPattern, /while/);
  assert.match(language.indentationRules.increaseIndentPattern, /elsif/);
  assert.match(language.indentationRules.increaseIndentPattern, /else\\s/);
});

test("scanSalLine pinta any y las palabras contextuales", () => {
  const scanned = scanSalLine("method V.get(&'a mut self) -> &'a any[Show]");
  assert.ok(scanned.types.some((span) => span.length === 3), "any");
  for (const word of ["mut", "self"]) {
    assert.ok(scanned.keywords.some((span) => span.length === word.length), word);
  }
  const protocol = scanSalLine("protocol Show");
  assert.ok(protocol.keywords.some((span) => span.start === 0 && span.length === 8));
});

test("la gramática colorea la sintaxis de diccionario y los símbolos", async () => {
  const grammar = JSON.parse(
    await readFile(path.join(extensionRoot, "syntaxes", "sal.tmLanguage.json"), "utf8"),
  ) as { repository: Record<string, { match: string }> };
  const words = (rule: string, line: string) =>
    [...line.matchAll(new RegExp(grammar.repository[rule].match, "g"))].map((m) => m[0]);
  const contextual = (line: string) => words("contextual", line);
  // `for`, `inline`, `delete` and `not` are words only where the parser makes them operators.
  assert.deepEqual(contextual("    d = {k: v for k, v in xs.items() if k not in seen}"), ["for", "not"]);
  assert.deepEqual(contextual("    inline for f in T.fields"), ["inline", "for"]);
  assert.deepEqual(contextual("    delete d.server.port"), ["delete"]);
  assert.deepEqual(contextual("fn delete(x: Int) -> Int"), []);
  assert.deepEqual(contextual("    format = not_found + forward"), []);
  assert.deepEqual(contextual("    for kin = 1"), []);
  // `:ok` and `:"a b"` are symbols; an annotation `x:Int` or `f(a):` is not.
  const symbols = (line: string) => words("symbol", line);
  assert.deepEqual(symbols('    m = {:ok: 1, [:"a b"]: 2}'), [":ok", ':"a b"']);
  assert.deepEqual(symbols("fn f(a:Int) -> Int"), []);
  assert.deepEqual(symbols("    let y:Int = g(x):"), []);
  assert.deepEqual(words("effect", "fn main() -> Int ! alloc, panic, io"), ["alloc", "panic", "io"]);
  assert.ok(grammar.repository["type-builtin"].match.includes("Symbol"));
  assert.ok(scanSalLine("fn f() -> Int ! panic").effects.some((s) => s.length === 5));
  assert.ok(scanSalLine("    s: Symbol").types.some((s) => s.length === 6));
});

test("scanSalLine marca String y struct en sitios distintos", () => {
  const structLine = scanSalLine("struct Spec");
  assert.ok(structLine.keywords.some((s) => s.start === 0 && s.length === 6));
  assert.ok(structLine.types.some((s) => s.start === 7 && s.length === 4));
  const typed = scanSalLine("    mode: Int");
  assert.ok(typed.types.some((s) => s.start >= 10 && s.length === 3));
});

test("una constante de módulo se indexa y no se pinta como tipo", () => {
  const text = "MAX = 64\nNAME: String = \"sal\"\n\nfn main() -> Int\n    MAX\n";
  const names = functionDefinitionsIn(text).map((def) => def.name).sort();
  assert.deepEqual(names, ["MAX", "NAME", "main"]);
  const use = text.split("\n")[4];
  const ident = identifierAt(text, 4, use.indexOf("MAX"));
  assert.equal(ident?.name, "MAX");
  const defs = definitionsOf({
    name: "MAX",
    sourceFile: "/tmp/main.sal",
    sourceText: text,
    projectRoot: "/tmp",
    dependencyBases: [],
    files: memfs({}),
  });
  assert.equal(defs.length, 1);
  assert.equal(defs[0].location.line, 0);
  assert.equal(defs[0].location.character, 0);
  const scanned = scanSalLine("MAX = 1");
  assert.equal(scanned.types.length, 0);
  const typed = scanSalLine("value: Spec");
  assert.ok(typed.types.some((span) => span.length === 4));
});

test("method y static indexan T__nombre", () => {
  const text = "method List.push(v: Int) -> List\n    xs\n\nstatic List.new() -> List\n    xs\n";
  const names = functionDefinitionsIn(text).map((def) => def.name).sort();
  assert.deepEqual(names, ["List__new", "List__push", "new", "push"]);
});

test("Ctrl+clic sobre una llamada abre el nombre del fn", () => {
  const text = "fn helper() -> Int\n    1\n\nfn main() -> Int\n    helper()\n";
  const callLine = text.split("\n")[4];
  const ident = identifierAt(text, 4, callLine.indexOf("helper"));
  assert.equal(ident?.name, "helper");
  const defs = definitionsOf({
    name: ident?.name ?? "",
    sourceFile: "/proj/main.sal",
    sourceText: text,
    projectRoot: "/proj",
    dependencyBases: [],
    files: memfs({}),
  });
  assert.equal(defs.length, 1);
  assert.equal(defs[0].filePath, path.resolve("/proj/main.sal"));
  assert.deepEqual(defs[0].location, { line: 0, character: 3, length: 6 });
});

test("una función importada se resuelve en el módulo y en el grafo", () => {
  const files = memfs({
    "/proj/main.sal": 'import b\n\nfn main() -> Int\n    helper()\n',
    "/proj/b.sal": 'import "c.sal"\n\nfn other() -> Int\n    0\n',
    "/proj/c.sal": "fn helper() -> Int\n    42\n",
    "/proj/aside.sal": "fn helper() -> Int\n    0\n",
  });
  const defs = definitionsOf({
    name: "helper",
    sourceFile: "/proj/main.sal",
    sourceText: 'import b\n\nfn main() -> Int\n    helper()\n',
    projectRoot: "/proj",
    dependencyBases: [],
    files,
  });
  assert.deepEqual(
    defs.map((def) => def.filePath),
    [path.resolve("/proj/c.sal")],
  );
  assert.equal(defs[0].location.character, 3);
});

test("el fn local gana al importado y una palabra del lexer no es una función", () => {
  const text = 'import "b.sal"\n\nfn helper() -> Int\n    1\n';
  const files = memfs({
    "/proj/b.sal": "fn helper() -> Int\n    2\n",
  });
  const local = definitionsOf({
    name: "helper",
    sourceFile: "/proj/main.sal",
    sourceText: text,
    projectRoot: "/proj",
    dependencyBases: [],
    files,
  });
  assert.deepEqual(
    local.map((def) => def.filePath),
    [path.resolve("/proj/main.sal")],
  );
  assert.deepEqual(
    definitionsOf({
      name: "if",
      sourceFile: "/proj/main.sal",
      sourceText: text,
      projectRoot: "/proj",
      dependencyBases: [],
      files,
    }),
    [],
  );
});

test("un fn comentado, una cadena y un import no son destinos", () => {
  const commented = "# fn helper() -> Int\nfn main() -> Int\n    0\n";
  assert.deepEqual(
    functionDefinitionsIn(commented).map((def) => def.name),
    ["main"],
  );
  const quoted = 'fn main() -> Int\n    print("helper")\n';
  const quotedLine = quoted.split("\n")[1];
  assert.equal(identifierAt(quoted, 1, quotedLine.indexOf("helper")), null);
  const imported = "import helper\n\nfn main() -> Int\n    0\n";
  assert.equal(identifierAt(imported, 0, imported.indexOf("helper")), null);
  const interp = 'fn helper() -> Int\n    1\n\nfn main() -> Int\n    "{helper}"\n';
  const interpLine = interp.split("\n")[4];
  assert.equal(identifierAt(interp, 4, interpLine.indexOf("helper"))?.name, "helper");
});

test("el manifiesto más cercano fija la raíz para imports del subproyecto", () => {
  const files = memfs({
    "/seawater/Sal.toml": "",
    "/seawater/examples/blog/Sal.toml": "",
    "/seawater/examples/blog/app/controllers/posts.sal": "",
    "/seawater/examples/blog/sal_modules/io/io.sal": "",
  });
  const workspace = path.resolve("/seawater");
  const source = path.join(workspace, "examples/blog/config/routes.sal");
  const root = projectRootFor(source, workspace, files.isFile);
  assert.equal(root, path.join(workspace, "examples/blog"));
  assert.equal(projectRootFor(source, undefined, files.isFile), root);
  assert.equal(projectRootFor(path.join(workspace, "src/app.sal"), workspace, files.isFile), workspace);
  assert.equal(
    resolveImportPath("app/controllers/posts.sal", source, root, [], files.isFile),
    path.join(root, "app/controllers/posts.sal"),
  );
  assert.equal(
    resolveImportPath("io/io.sal", source, root, [], files.isFile),
    path.join(root, "sal_modules/io/io.sal"),
  );
});

test("sin manifiesto se conserva el workspace o el directorio del fichero suelto", () => {
  const files = memfs({ "/parent/Sal.toml": "" });
  const workspace = path.resolve("/parent/workspace");
  const source = path.join(workspace, "src/main.sal");
  assert.equal(projectRootFor(source, workspace, files.isFile), workspace);
  assert.equal(projectRootFor(source, undefined, () => false), path.dirname(source));
});

test("Sal.toml añade la base de un path de dependencia", () => {
  const manifest = '[package]\nname = "app"\n\n[dependencies]\nwidgets = { path = "vendor/widgets" }\n';
  const bases = dependencySearchBases("/proj", manifest);
  assert.deepEqual(bases, [path.resolve("/proj/vendor/widgets")]);
  const files = memfs({
    "/proj/vendor/widgets/util.sal": "fn widget() -> Int\n    1\n",
  });
  const hit = resolveImportPath(
    "widgets/util.sal",
    "/proj/main.sal",
    "/proj",
    bases,
    files.isFile,
  );
  assert.equal(hit, path.resolve("/proj/vendor/widgets/util.sal"));
});

function alternation(match: string): string[] {
  const inner = match.match(/\(\?:([^)]+)\)/);
  assert.ok(inner);
  return inner[1].split("|");
}

function memfs(files: Record<string, string>): TextFiles {
  const map = new Map(Object.entries(files).map(([file, text]) => [path.resolve(file), text]));
  return {
    isFile: (filePath) => map.has(path.resolve(filePath)),
    read: (filePath) => map.get(path.resolve(filePath)) ?? null,
  };
}

test("un buffer guardado no se copia", async () => {
  const saved = "/workspace/main.sal";
  const held = await materializeSource({
    directory: "/workspace",
    savedPath: saved,
    dirty: false,
    text: "fn main() -> Int\n    0\n",
  });
  assert.equal(held.path, saved);
  await held.cleanup();
});
