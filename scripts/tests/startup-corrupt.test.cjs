const assert = require("node:assert/strict");
const test = require("node:test");
const {
  locate,
  rustFn,
  registeredCommands,
} = require("./helpers/source.cjs");

test("startup recovers config and account files without an unchecked prompt", () => {
  const { source: config } = locate("recover_json(&config_path)");
  assert.match(
    config,
    /let config_path = <LauncherConfig as Storage>::file_path\(\)/
  );
  const { source: account } = locate("recover_json(&account_path)");
  assert.match(
    account,
    /let account_path = <AccountInfo as Storage>::file_path\(\)/
  );
  assert.ok(rustFn("take_startup_corrupt_files"));
  assert.ok(
    registeredCommands().some((command) =>
      /(^|::)take_startup_corrupt_files$/.test(command)
    )
  );

  const { source: handler } = locate('"take_startup_corrupt_files"', "frontend");
  assert.match(handler, /invoke<string\[\]>\("take_startup_corrupt_files"\)/);
  assert.match(handler, /已恢复默认设置。原文件备份为/);
  assert.match(handler, /需要重新登录。原文件备份为/);
});
