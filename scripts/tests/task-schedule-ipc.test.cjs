const assert = require("node:assert/strict");
const test = require("node:test");
const { read, locate, registeredCommands } = require("./helpers/source.cjs");

test("only the restricted resource-download entry is exposed over IPC", () => {
  const marker = "pub async fn schedule_progressive_task_group";
  const { source: commands } = locate(marker);
  const internal = commands.indexOf(marker);
  assert.ok(
    !commands.slice(0, internal).trimEnd().endsWith("#[tauri::command]")
  );
  assert.match(
    commands,
    /#\[tauri::command\]\s*pub async fn schedule_resource_download/
  );

  const registered = registeredCommands();
  assert.ok(registered.includes("tasks::commands::schedule_resource_download"));
  assert.ok(
    !registered.some((command) =>
      command.endsWith("::schedule_progressive_task_group")
    )
  );
  assert.match(
    read("src/services/task.ts"),
    /invoke\("schedule_resource_download"/
  );
});
