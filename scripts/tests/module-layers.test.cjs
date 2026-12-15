// Dependency direction of the modpack backend layers (code-structure review
// §3.1). The shared core (L0) and the format readers, components and
// writers (L1) sit below the install/update and
// publish features and must not reach up into them.
const assert = require("node:assert/strict");
const test = require("node:test");
const { read, sourceFiles } = require("./helpers/source.cjs");

const ROOT = "src-tauri/src/instance/modpack";
const CORE = `${ROOT}/core`;

// What the core may use, as `crate::` paths (prefix match).
const CORE_ALLOWED = [
  "file_error",
  "storage",
  "utils",
  "mod_loader",
  "instance::models",
  "instance::modpack::core",
];

const FEATURES = /\b(?:modpack|super)::(?:sync|publish|commands)\b/;

function code(file) {
  return read(file)
    .replace(/\/\/.*$/gm, "")
    .replace(/"(?:[^"\\]|\\.)*"/g, '""');
}

// Every `crate::...` path a file names; `use crate::{a::{b, c}, d}` trees are
// expanded to `a::b`, `a::c`, `d`.
function cratePaths(source) {
  const paths = [];
  const skip = (i) => i + /^\s*/.exec(source.slice(i))[0].length;
  // Reads one use tree at `i`; returns the index just after it.
  const tree = (at, prefix) => {
    let i = skip(at);
    let path = prefix;
    for (;;) {
      if (source[i] === "{") {
        i = skip(i + 1);
        while (source[i] !== "}") {
          const next = skip(tree(i, path));
          if (source[next] === ",") i = skip(next + 1);
          else if (next === i) throw new Error(`unreadable use tree at ${i}`);
          else i = next;
        }
        return i + 1;
      }
      const word = /^(\w+|\*)/.exec(source.slice(i));
      if (!word) break;
      path = path ? `${path}::${word[1]}` : word[1];
      i += word[0].length;
      if (!source.startsWith("::", i)) break;
      i += 2;
    }
    if (path !== prefix) paths.push(path);
    const alias = /^\s+as\s+\w+/.exec(source.slice(i));
    return alias ? i + alias[0].length : i;
  };
  for (const m of source.matchAll(/\bcrate::/g)) tree(m.index + 7, "");
  return paths;
}

test("the shared modpack core uses only the layers below it", () => {
  const files = sourceFiles(CORE, /\.rs$/);
  assert.ok(files.length > 5);
  for (const file of files) {
    const source = code(file);
    assert.doesNotMatch(source, FEATURES, file);
    assert.doesNotMatch(source, /super::super/, file);
    const outside = cratePaths(source).filter(
      (path) =>
        !CORE_ALLOWED.some(
          (allowed) => path === allowed || path.startsWith(`${allowed}::`)
        )
    );
    assert.deepEqual(outside, [], file);
  }
});

test("the modpack formats do not depend on update or publish", () => {
  const files = [`${ROOT}/export.rs`];
  for (const layer of ["formats", "components"]) {
    const modules = sourceFiles(`${ROOT}/${layer}`, /\.rs$/);
    assert.ok(modules.length > 3);
    files.push(...modules);
  }
  for (const file of files) {
    const source = code(file);
    assert.doesNotMatch(source, FEATURES, file);
    assert.deepEqual(cratePaths(source).filter((path) => FEATURES.test(path)), [], file);
  }
});

test("the layer check sees grouped and nested paths", () => {
  assert.deepEqual(
    cratePaths(
      "use crate::file_error::AtPath;\n" +
        "use crate::{storage::x as s, instance::modpack::sync::{y, z::*,},\n};\n" +
        "let a = crate::utils::fs::f(1);"
    ),
    [
      "file_error::AtPath",
      "storage::x",
      "instance::modpack::sync::y",
      "instance::modpack::sync::z::*",
      "utils::fs::f",
    ]
  );
});
