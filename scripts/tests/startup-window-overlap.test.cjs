const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { root, locate, rustFn } = require("./helpers/source.cjs");

const config = JSON.parse(
  fs.readFileSync(path.join(root, "src-tauri/tauri.conf.json"), "utf8")
);

test("early frontend windows keep their real routes", () => {
  for (const [label, url] of [["main", "/"], ["tray_popup", "/tray-popup"]]) {
    const window = config.app.windows.find((item) => item.label === label);
    assert.equal(window.create, true, label);
    assert.equal(window.url, url, label);
  }
  assert.equal(fs.existsSync(path.join(root, "public/startup.html")), false);
});

test("early application commands wait until all managed state exists", () => {
  assert.match(rustFn("startup_invoke_handler"), /\.submit\(invoke\)/);
  assert.ok(rustFn("release_startup_invokes"));
  assert.ok(locate("pending.push(item)"));
  const { source } = locate("release_startup_invokes();");
  const manage = source.indexOf("app.manage(Mutex::new(local_ygg_server.clone()))");
  const release = source.indexOf("release_startup_invokes();");
  const background = source.indexOf("check if full account feature");
  assert.ok(manage >= 0 && release > manage && background > release);
});
