const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const ts = require("typescript");

const ROOT = path.resolve(__dirname, "../..");

function loadVustbModel() {
  const filePath = path.join(ROOT, "src/models/vustb.ts");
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

test("isVustbManager grants publish access to manager groups and whitelisted users", () => {
  const { isVustbManager, isVustbAdmin } = loadVustbModel();
  assert.equal(isVustbManager(null), false);
  assert.equal(
    isVustbManager({ userGroup: "user", modpackPublishEnabled: false }),
    false
  );
  assert.equal(isVustbManager({ userGroup: "user" }), false);
  assert.equal(
    isVustbManager({ userGroup: "user", modpackPublishEnabled: true }),
    true
  );
  assert.equal(
    isVustbManager({ userGroup: "server_manager", modpackPublishEnabled: false }),
    true
  );
  assert.equal(
    isVustbAdmin({ userGroup: "user", modpackPublishEnabled: true }),
    false
  );
  assert.equal(
    isVustbAdmin({ userGroup: "admin", modpackPublishEnabled: false }),
    true
  );
});
