// The error codes the backend sends (`USTBLError` carries the strum Display
// text of a Rust error enum) and what the frontend knows of them: the enums of
// `src/enums/service-error.ts` and the `Services.*.error.description` texts of
// every locale. Neither side is generated from the other, so drift shows up
// only here.
const assert = require("node:assert/strict");
const test = require("node:test");
const { read, locate, block } = require("./helpers/source.cjs");

const LOCALES = ["en", "fr", "ja", "zh-Hans", "zh-Hant"];

// Rust enum -> the TS enum that mirrors it.
const MIRRORS = {
  AccountError: "AccountServiceError",
  InstanceError: "InstanceError",
  LauncherConfigError: "ConfigServiceError",
  ResourceError: "ResourceServiceError",
  LaunchError: "LaunchServiceError",
};

// strum's SCREAMING_SNAKE_CASE (heck): a word starts at an upper-case letter
// after a lower-case letter or digit, and at the last capital of a run that
// a lower-case letter follows (`InstanceNotFoundByID` -> ..._BY_ID).
function screamingSnake(name) {
  return name
    .replace(/([a-z\d])([A-Z])/g, "$1_$2")
    .replace(/([A-Z]+)([A-Z][a-z])/g, "$1_$2")
    .toUpperCase();
}

function rustCodes(name) {
  const marker = `pub enum ${name} {`;
  const source = locate(marker).source.replace(/\r\n/g, "\n");
  const at = source.indexOf(marker);
  const attributes = source.slice(source.lastIndexOf("\n\n", at), at);
  assert.match(
    attributes,
    /#\[strum\(serialize_all = "SCREAMING_SNAKE_CASE"\)\]/,
    name
  );
  const body = block(source.slice(at), marker, "{", true);
  const inner = body
    .slice(body.indexOf("{") + 1, body.lastIndexOf("}"))
    .replace(/\/\/.*$/gm, "");
  // A per-variant rename would make the code differ from the variant name.
  assert.doesNotMatch(inner, /#\[strum/, name);
  return [...inner.matchAll(/^\s*([A-Z]\w*)\s*[,({\r\n]/gm)].map((m) =>
    screamingSnake(m[1])
  );
}

function tsCodes(name) {
  const source = read("src/enums/service-error.ts");
  const body = block(source, `export enum ${name} {`, "{", false);
  return [...body.matchAll(/=\s*"([A-Z0-9_]+)"/g)].map((m) => m[1]);
}

function localeErrorCodes(locale) {
  const json = JSON.parse(read(`src/locales/${locale}.json`));
  const codes = new Set();
  (function walk(node, path) {
    for (const [key, value] of Object.entries(node)) {
      if (value && typeof value === "object") walk(value, [...path, key]);
      else if (path.at(-1) === "description" && path.at(-2) === "error")
        codes.add(key);
    }
  })(json.Services, []);
  return codes;
}

test("variant names convert to the codes strum displays", () => {
  assert.equal(
    screamingSnake("InstanceNotFoundByID"),
    "INSTANCE_NOT_FOUND_BY_ID"
  );
  assert.equal(screamingSnake("XstsBanned"), "XSTS_BANNED");
  assert.equal(screamingSnake("ModpackUpdateBusy"), "MODPACK_UPDATE_BUSY");
});

test("every code a TS error enum lists is one its Rust enum sends", () => {
  for (const [rust, ts] of Object.entries(MIRRORS)) {
    const sent = new Set(rustCodes(rust));
    assert.ok(sent.size > 0, rust);
    const unknown = tsCodes(ts).filter((code) => !sent.has(code));
    assert.deepEqual(unknown, [], `${ts} codes missing from ${rust}`);
  }
});

// Locale error codes no Rust enum sends.
const NOT_SENT = {
  // The frontend's own fallback for a failed task that carries no code
  // (src/features/modpack-update/modpack-update-task.ts, src/features/campus-install/campus-install-task.ts).
  UNKNOWN_ERROR: "frontend fallback",
  // Upstream text for deleteGameServer; delete_game_server never reports a
  // missing server (it filters the list). Kept as found.
  SERVER_NOT_FOUND: "unused upstream text",
};

test("every locale describes the same error codes, all of them sent by Rust", () => {
  const sent = new Set(Object.keys(MIRRORS).flatMap(rustCodes));
  const reference = localeErrorCodes("en");
  for (const locale of LOCALES) {
    assert.deepEqual(
      [...localeErrorCodes(locale)].sort(),
      [...reference].sort(),
      locale
    );
  }
  const unknown = [...reference]
    .filter((code) => !sent.has(code) && !(code in NOT_SENT))
    .sort();
  assert.deepEqual(unknown, []);
  for (const code of Object.keys(NOT_SENT)) {
    assert.ok(reference.has(code), `${code} is no longer described`);
    assert.ok(!sent.has(code), `${code} is now sent by Rust`);
  }
});
