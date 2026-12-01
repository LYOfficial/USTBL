const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const ts = require("typescript");

const root = path.resolve(__dirname, "..", "..");

function loadTsModule(relativePath, globals = {}) {
  const fullPath = path.join(root, relativePath);
  const source = fs.readFileSync(fullPath, "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2020,
    },
  });
  const mod = { exports: {} };
  const context = vm.createContext({
    module: mod,
    exports: mod.exports,
    require: () => ({}),
    ...globals,
  });
  vm.runInContext(outputText, context, { filename: fullPath });
  return mod.exports;
}

test("FORGE_FOUND_DUPLICATE_MODS and FORGE_ERROR match multi-line logs", () => {
  const source = fs.readFileSync(
    path.join(root, "src/utils/game-error.ts"),
    "utf8"
  );
  assert.doesNotMatch(source, /\\R/);

  const dupMatch = source.match(
    /key:\s*"FORGE_FOUND_DUPLICATE_MODS",\s*pattern:\s*(\/[^\n]+\/),/
  );
  assert.ok(dupMatch);
  const dupRegex = vm.runInNewContext(dupMatch[1]);
  assert.ok(
    dupRegex.test(
      "Found duplicate mods:\r\n\tMod ID: 'jei' from mod files: a.jar, b.jar\r\n"
    )
  );

  const forgeErrMatch = source.match(
    /key:\s*"FORGE_ERROR",\s*pattern:\s*(\/[^\n]+\/),/
  );
  assert.ok(forgeErrMatch);
  const forgeErrRegex = vm.runInNewContext(forgeErrMatch[1]);
  assert.ok(
    forgeErrRegex.test(
      "An exception was thrown, the game will display an error screen and halt.\njava.lang.RuntimeException: boom\n\tat net.minecraftforge.fml.ModLoader.load(ModLoader.java:100)\n"
    )
  );
});

test("clearAllFriendMessages clears all friend chat cache entries on logout", () => {
  const store = new Map([
    ["ustbl.friend-message-cache.v1.1.2", "[]"],
    ["ustbl.friend-message-cache.v1.1.3", "[]"],
    ["other.setting", "keep"],
  ]);
  const localStorage = {
    get length() {
      return store.size;
    },
    key(i) {
      return Array.from(store.keys())[i] ?? null;
    },
    getItem(k) {
      return store.has(k) ? store.get(k) : null;
    },
    setItem(k, v) {
      store.set(k, String(v));
    },
    removeItem(k) {
      store.delete(k);
    },
  };
  const mod = loadTsModule("src/services/friend-message-cache.ts", {
    window: { localStorage },
  });
  mod.clearAllFriendMessages();
  assert.equal(store.has("ustbl.friend-message-cache.v1.1.2"), false);
  assert.equal(store.has("ustbl.friend-message-cache.v1.1.3"), false);
  assert.equal(store.get("other.setting"), "keep");

  const panelSource = fs.readFileSync(
    path.join(root, "src/components/vustb-account-panel.tsx"),
    "utf8"
  );
  assert.match(panelSource, /clearAllFriendMessages\(\)/);
});

test("SyncConfigExportModal does not trigger export inside setCountdown updater and guards stale close", () => {
  const source = fs.readFileSync(
    path.join(root, "src/components/modals/sync-config-modals.tsx"),
    "utf8"
  );
  assert.match(source, /requestIdRef/);
  assert.match(source, /isOpenRef/);
  assert.doesNotMatch(
    source,
    /setCountdown\(\(prevCountdown\)\s*=>\s*\{[\s\S]*?handleExportLauncherConfig/
  );
});
