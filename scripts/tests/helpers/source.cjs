// Source lookups for the tests that assert on code shape. They find code by
// what it defines, not by which file it sits in or what happens to follow it,
// so moving or splitting a file does not break them.
const fs = require("node:fs");
const path = require("node:path");

const root = path.join(__dirname, "../../..");

function read(file) {
  return fs.readFileSync(path.join(root, file), "utf8");
}

function sourceFiles(directory, pattern) {
  return fs
    .readdirSync(path.join(root, directory), { withFileTypes: true })
    .flatMap((entry) => {
      const file = path.posix.join(directory, entry.name);
      if (entry.isDirectory()) return sourceFiles(file, pattern);
      return pattern.test(entry.name) ? [file] : [];
    });
}

const RUST = { directory: "src-tauri/src", pattern: /\.rs$/ };
const FRONTEND = { directory: "src", pattern: /\.(ts|tsx)$/ };

function scopeOf(scope) {
  if (scope === "rust") return RUST;
  if (scope === "frontend") return FRONTEND;
  return scope;
}

/** Every source file of `scope` ("rust" or "frontend"), joined. */
function allSources(scope) {
  const { directory, pattern } = scopeOf(scope);
  return sourceFiles(directory, pattern)
    .map((file) => read(file))
    .join("\n");
}

/** The one file of `scope` that contains `marker`. */
function locate(marker, scope = "rust") {
  const { directory, pattern } = scopeOf(scope);
  const hits = sourceFiles(directory, pattern).filter((file) =>
    read(file).includes(marker)
  );
  if (hits.length !== 1) {
    throw new Error(
      `expected one file with ${JSON.stringify(marker)}, found: ${hits.join(", ") || "none"}`
    );
  }
  return { file: hits[0], source: read(hits[0]) };
}

const CLOSERS = { "(": ")", "[": "]", "{": "}" };

// Index just past the bracket group that opens at `start`. Skips comments
// and string literals; Rust lifetimes are not mistaken for char literals,
// and a JS quote that does not close on its line (JSX text) is plain text.
function groupEnd(source, start, rust) {
  const stack = [];
  for (let i = start; i < source.length; i++) {
    const c = source[i];
    const next = source[i + 1];
    if (c === "/" && next === "/") {
      i = source.indexOf("\n", i);
      if (i < 0) break;
      continue;
    }
    if (c === "/" && next === "*") {
      i = source.indexOf("*/", i + 2) + 1;
      continue;
    }
    if (rust && c === "r" && /[#"]/.test(next) && !/\w/.test(source[i - 1])) {
      const raw = /^r(#*)"/.exec(source.slice(i));
      if (raw) {
        i = source.indexOf(`"${raw[1]}`, i + raw[0].length) + raw[1].length;
        continue;
      }
    }
    if (c === '"' || c === "`" || (c === "'" && !rust)) {
      let j = i + 1;
      while (j < source.length && source[j] !== c) {
        if (source[j] === "\\") j++;
        else if (source[j] === "\n" && c !== "`" && !rust) break;
        j++;
      }
      if (source[j] === c) i = j;
      continue;
    }
    if (rust && c === "'") {
      if (next === "\\") i = source.indexOf("'", i + 3);
      else if (source[i + 2] === "'") i += 2;
      continue;
    }
    if (CLOSERS[c]) stack.push(CLOSERS[c]);
    else if (c === ")" || c === "]" || c === "}") {
      if (stack.pop() !== c) throw new Error(`unbalanced ${c} at ${i}`);
      if (stack.length === 0) return i + 1;
    }
  }
  throw new Error("unterminated group");
}

/**
 * The text from `marker` to the end of the first `opener` group after it:
 * `block(src, "const chooseAll")` is that callback's head and body,
 * `block(src, "useEffect(", "(")` the whole effect call.
 */
function block(source, marker, opener = "{", rust = undefined) {
  const start = source.indexOf(marker);
  if (start < 0) throw new Error(`missing ${JSON.stringify(marker)}`);
  const open = source.indexOf(opener, start + marker.length - 1);
  if (open < 0) throw new Error(`no ${opener} after ${JSON.stringify(marker)}`);
  const isRust = rust ?? /\bfn\s/.test(marker);
  return source.slice(start, groupEnd(source, open, isRust));
}

/** The innermost `opener(...)` call around `inner`, e.g. the `useEffect(` that runs it. */
function enclosingCall(source, inner, opener) {
  const at = source.indexOf(inner);
  if (at < 0) throw new Error(`missing ${JSON.stringify(inner)}`);
  for (let start = source.lastIndexOf(opener, at); start >= 0; ) {
    const open = start + opener.length - 1;
    const end = groupEnd(source, open, false);
    if (end > at) return source.slice(start, end);
    start = source.lastIndexOf(opener, start - 1);
  }
  throw new Error(`no ${opener} around ${JSON.stringify(inner)}`);
}

/** Signature and body of the Rust function `name`, wherever it lives. */
function rustFn(name) {
  const { directory, pattern } = RUST;
  const matcher = new RegExp(`\\bfn ${name}\\s*[<(]`);
  const hits = sourceFiles(directory, pattern).filter((file) =>
    matcher.test(read(file))
  );
  if (hits.length !== 1) {
    throw new Error(`expected one fn ${name}, found: ${hits.join(", ") || "none"}`);
  }
  const source = read(hits[0]);
  const at = source.search(matcher);
  return block(source.slice(at), `fn ${name}`, "{", true);
}

/**
 * Every registered command path, without a leading `crate::`: the lists the
 * domains hand to `collect_commands!` (`$next!([$($acc)* ...])`), the list
 * `lib.rs` starts it with, and any plain `generate_handler!` list.
 */
function registeredCommands() {
  const sources = allSources("rust");
  const lists = [
    ...sources.split("generate_handler![").slice(1),
    ...sources.split("$next!([$($acc)*").slice(1),
    ...sources.split(/collect_commands!\(\s*\[/).slice(1),
  ];
  return lists
    .flatMap((rest) => rest.slice(0, rest.indexOf("]")).split(","))
    .map((entry) =>
      entry
        .replace(/\/\/.*$/gm, "")
        .trim()
        .replace(/^crate::/, "")
    )
    .filter((entry) => entry && !entry.startsWith("$"));
}

module.exports = {
  root,
  read,
  sourceFiles,
  allSources,
  locate,
  block,
  enclosingCall,
  rustFn,
  registeredCommands,
};
