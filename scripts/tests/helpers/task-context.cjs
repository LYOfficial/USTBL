function loadTaskContext(load, requireModule) {
  const modules = new Map();
  const requireTaskModule = (name) => {
    if (!name.startsWith("@/contexts/task/")) return requireModule(name);
    if (!modules.has(name)) {
      modules.set(name, load(`src/${name.slice(2)}.ts`, requireTaskModule));
    }
    return modules.get(name);
  };
  return load("src/contexts/task.tsx", requireTaskModule);
}

module.exports = { loadTaskContext };
