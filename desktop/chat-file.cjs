const fs = require("node:fs/promises");
const path = require("node:path");

function inside(root, file) {
  const rel = path.relative(root, file);
  return rel !== "" && rel !== ".." && !rel.startsWith(`..${path.sep}`) && !path.isAbsolute(rel);
}

async function resolveChatFile(workspace, target) {
  if (typeof workspace !== "string" || !path.isAbsolute(workspace)) return null;
  if (typeof target !== "string" || !path.isAbsolute(target) || !inside(workspace, target)) return null;
  try {
    const [root, file] = await Promise.all([fs.realpath(workspace), fs.realpath(target)]);
    if (!inside(root, file) || !(await fs.stat(file)).isFile()) return null;
    return file;
  } catch {
    return null;
  }
}

module.exports = { resolveChatFile };
