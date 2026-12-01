const assert = require("node:assert/strict");
const test = require("node:test");
const { read, allSources, locate, rustFn } = require("./helpers/source.cjs");

test("only launcher and account saves turn protection into a logged no-op", () => {
  const storage = read("src-tauri/src/storage.rs");
  assert.match(storage, /fn write_json_or_skip_protected/);
  assert.match(storage, /Skipping write-protected JSON save/);
  for (const name of [
    "src-tauri/src/launcher_config/models.rs",
    "src-tauri/src/account/models.rs",
  ]) {
    assert.match(read(name), /write_json_or_skip_protected/, name);
  }
  assert.match(storage, /return Err\(io::Error::new\([\s\S]*write is protected for this run/);
});

test("startup read protection is delivered once with the approved Q3 copy", () => {
  assert.ok(rustFn("take_startup_write_protected_files"));
  // One definition and one call for each of the two files.
  assert.equal(
    (allSources("rust").match(/record_write_protection\(/g) || []).length,
    3
  );
  const { source: frontend } = locate(
    '"take_startup_write_protected_files"',
    "frontend"
  );
  assert.match(frontend, /take_startup_write_protected_files/);
  assert.ok(
    frontend.includes(
      "无法读取启动器设置文件（可能被其他程序占用）。本次使用默认设置，运行期间的修改不会保存。请关闭占用程序后重启启动器。"
    )
  );
  assert.ok(
    frontend.includes(
      "无法读取账号文件（可能被其他程序占用）。本次登录及账号修改不会保存。请关闭占用程序后重启启动器。"
    )
  );
});
