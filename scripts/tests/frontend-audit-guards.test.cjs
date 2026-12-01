const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..", "..");

function readSource(relativePath) {
  return fs.readFileSync(path.join(root, relativePath), "utf8");
}

test("local modpack update fails closed when unofficial downloads check fails", () => {
  const source = readSource("src/hooks/local-modpack-update.tsx");
  assert.match(
    source,
    /if\s*\(\s*unofficial\.status\s*!==\s*"success"\s*\)\s*\{[\s\S]*?return false;/
  );
  assert.doesNotMatch(source, /unofficial\.status\s*===\s*"success"\s*&&/);
});

test("startup corrupt and write-protected warnings are fetched once without toast dependency", () => {
  const source = readSource(
    "src/components/special/global-event-handler.tsx"
  );
  const start = source.indexOf("const startupWarningsFetchedRef");
  assert.notEqual(start, -1);
  const block = source.slice(start, start + 1400);
  assert.match(block, /startupWarningsFetchedRef/);
  assert.match(block, /toastRef\.current/);
  assert.match(block, /take_startup_corrupt_files/);
  assert.match(block, /take_startup_write_protected_files/);
  assert.match(block, /\},\s*\[isStandAlone\]\);/);
});

test("replanForPicks ignores stale responses when roundRef advances", () => {
  const source = readSource(
    "src/components/modals/update-modpack-modal.tsx"
  );
  const start = source.indexOf("const replanForPicks =");
  assert.notEqual(start, -1);
  const block = source.slice(start, start + 1200);
  assert.match(block, /const round = roundRef\.current;/);
  assert.match(block, /if\s*\(\s*roundRef\.current\s*!==\s*round\s*\)\s*return;/);
});

test("publish modal guards double submit synchronously and resets fields on reopen", () => {
  const source = readSource(
    "src/components/modals/publish-modpack-modal.tsx"
  );
  assert.match(source, /const publishingRef = useRef\(false\);/);
  assert.match(source, /if\s*\(\s*publishingRef\.current\s*\)\s*return;/);
  assert.match(source, /setProjectName\(instanceName\);/);
  assert.match(source, /setVersionNumber\(""\);/);
});
