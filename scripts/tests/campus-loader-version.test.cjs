const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const ts = require("typescript");

const ROOT = path.resolve(__dirname, "../..");

function loadCampusModpackModel() {
  const filePath = path.join(ROOT, "src/models/campus-modpack.ts");
  const source = fs.readFileSync(filePath, "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2020,
    },
  });
  const mod = { exports: {} };
  const fn = new Function("exports", "module", "require", outputText);
  fn(mod.exports, mod, () => ({}));
  return mod.exports;
}

test("canonicalCampusLoaderVersion strips Forge and NeoForge prefixes", () => {
  const { canonicalCampusLoaderVersion } = loadCampusModpackModel();
  assert.equal(
    canonicalCampusLoaderVersion("forge", "1.20.1-forge-47.4.28"),
    "47.4.28"
  );
  assert.equal(
    canonicalCampusLoaderVersion("forge", "1.20.1-Forge-47.4.28"),
    "47.4.28"
  );
  assert.equal(
    canonicalCampusLoaderVersion("forge", "forge-47.4.28"),
    "47.4.28"
  );
  assert.equal(
    canonicalCampusLoaderVersion("forge", "1.20.1-47.4.28"),
    "47.4.28"
  );
  assert.equal(
    canonicalCampusLoaderVersion("legacyforge", "1.7.10-forge-10.13.4.1614"),
    "10.13.4.1614"
  );
  assert.equal(
    canonicalCampusLoaderVersion("forge", "1.12.2-forge1.12.2-14.23.5.2847"),
    "14.23.5.2847"
  );
  assert.equal(
    canonicalCampusLoaderVersion("forge", "1.7.10-Forge10.13.4.1614-1.7.10"),
    "10.13.4.1614"
  );
  assert.equal(canonicalCampusLoaderVersion("forge", "47.4.28"), "47.4.28");
  assert.equal(
    canonicalCampusLoaderVersion("neoforge", "neoforge-26.1.2.87"),
    "26.1.2.87"
  );
  assert.equal(
    canonicalCampusLoaderVersion("neoforge", "NeoForge-21.1.73"),
    "21.1.73"
  );
  assert.equal(
    canonicalCampusLoaderVersion("neoforge", "1.20.1-forge-47.1.106"),
    "1.20.1-47.1.106"
  );
  assert.equal(
    canonicalCampusLoaderVersion("neoforge", "1.20.1-47.1.106"),
    "1.20.1-47.1.106"
  );
  assert.equal(
    canonicalCampusLoaderVersion("fabric", "neoforge-0.16.0"),
    "neoforge-0.16.0"
  );
});

test("install-campus-modpack-modal matches loader versions via canonicalCampusLoaderVersion", () => {
  const source = fs.readFileSync(
    path.join(ROOT, "src/features/campus-install/install-campus-modpack-modal.tsx"),
    "utf8"
  );
  assert.match(source, /canonicalCampusLoaderVersion\(/);
  assert.match(source, /item\.version === canonicalVersion/);
});
