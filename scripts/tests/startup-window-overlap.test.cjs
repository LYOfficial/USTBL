const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { root, locate, block, rustFn } = require("./helpers/source.cjs");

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
  // `lib.rs` runs every domain's `setup` (managed state), then releases the
  // held commands, then starts the domains' background tasks.
  const { source } = locate("release_startup_invokes();");
  const release = source.indexOf("release_startup_invokes();");
  const setups = [...source.matchAll(/\w+::setup\(app\)/g)].map((m) => m.index);
  const spawns = [...source.matchAll(/\w+::spawn_background\(app/g)].map(
    (m) => m.index
  );
  assert.ok(setups.length > 0 && spawns.length > 0);
  assert.ok(Math.max(...setups) < release && Math.min(...spawns) > release);
  assert.ok(source.includes("account::setup(app)"));
  assert.ok(source.includes("account::spawn_background(app)"));

  // The last managed state and the first background task of the account domain.
  const { source: account } = locate("check if full account feature");
  const setup = block(account, "pub fn setup(");
  const spawn = block(account, "pub fn spawn_background(");
  assert.match(setup, /app\.manage\(Mutex::new\(local_ygg_server\)\)/);
  assert.match(spawn, /check if full account feature/);
});
