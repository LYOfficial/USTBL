const test = require("node:test");
const assert = require("node:assert/strict");
const { read, locate, block, enclosingCall } = require("./helpers/source.cjs");

test("local modpack update fails closed when unofficial downloads check fails", () => {
  const source = read("src/features/modpack-update/local-modpack-update.tsx");
  assert.match(
    source,
    /if\s*\(\s*unofficial\.status\s*!==\s*"success"\s*\)\s*\{[\s\S]*?return false;/
  );
  assert.doesNotMatch(source, /unofficial\.status\s*===\s*"success"\s*&&/);
});

test("startup corrupt and write-protected warnings are fetched once without toast dependency", () => {
  const marker = '"take_startup_corrupt_files"';
  const { source } = locate(marker, "frontend");
  const effect = enclosingCall(source, marker, "useEffect(");
  assert.match(effect, /startupWarningsFetchedRef\.current/);
  assert.match(effect, /toastRef\.current/);
  assert.match(effect, /take_startup_write_protected_files/);
  assert.match(effect, /\},\s*\[isStandAlone\]\)$/);
});

test("replanForPicks ignores stale responses when roundRef advances", () => {
  const { source } = locate("const replanForPicks =", "frontend");
  const replan = block(source, "const replanForPicks =", "(");
  assert.match(replan, /const round = roundRef\.current;/);
  assert.match(
    replan,
    /if\s*\(\s*roundRef\.current\s*!==\s*round\s*\)\s*return;/
  );
});

test("publish modal guards double submit synchronously and resets fields on reopen", () => {
  const { source: publishSource } = locate(
    "export function useCampusPublish",
    "frontend"
  );
  const handlePublish = block(publishSource, "const handlePublish =", "(");
  assert.match(publishSource, /const publishingRef = useRef\(false\);/);
  assert.match(
    handlePublish,
    /if\s*\(\s*publishingRef\.current\s*\)\s*return;/
  );

  const { source: targetSource } = locate(
    "export function usePublishTarget",
    "frontend"
  );
  const effect = enclosingCall(
    targetSource,
    "setProjectName(instanceName);",
    "useEffect("
  );
  assert.match(effect, /setProjectName\(instanceName\);/);
  assert.match(effect, /setVersionNumber\(""\);/);
});
