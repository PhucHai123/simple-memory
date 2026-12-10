"use strict";

const fs = require("node:fs");
const path = require("node:path");

// pnpm keeps the real files of a package under a store (`.../pnpm/store/...`) or under `node_modules/.pnpm`.
function isPnpmPath(resolved) {
  const segments = resolved.split(path.sep);
  if (segments.includes(".pnpm")) {
    return true;
  }
  return segments.some((segment, i) => segment === "pnpm" && segments[i + 1] === "store");
}

function detectInstallMethod(packageRoot, realpath = fs.realpathSync) {
  let resolved = packageRoot;
  try {
    resolved = realpath(packageRoot);
  } catch {
    resolved = packageRoot;
  }
  return isPnpmPath(resolved) ? "pnpm" : "npm";
}

module.exports = {
  detectInstallMethod,
};
