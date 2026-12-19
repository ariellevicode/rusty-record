// Collects the signed Windows installers into one folder and writes the
// `latest.json` the in-app updater reads from the newest GitHub release.
//
// Usage (CI, on a v* tag):
//   node scripts/make-latest-json.mjs <bundle dir> <tag> <owner/repo> <out dir>
//
// Fails loudly instead of publishing a release the updater can't use.

import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";

const [bundleDir, tag, repo, outDir] = process.argv.slice(2);
if (!bundleDir || !tag || !repo || !outDir) {
  console.error("usage: make-latest-json.mjs <bundle dir> <tag> <owner/repo> <out dir>");
  process.exit(2);
}

const fail = (msg) => {
  console.error(`::error::${msg}`);
  process.exit(1);
};

const conf = JSON.parse(readFileSync("src-tauri/tauri.conf.json", "utf8"));
const version = tag.replace(/^v/, "");
if (conf.version !== version) {
  fail(`Tag ${tag} doesn't match the version in src-tauri/tauri.conf.json (${conf.version}). Bump the version first, or the app would offer the same update forever.`);
}
const pubkey = conf.plugins?.updater?.pubkey ?? "";
if (!pubkey || pubkey.startsWith("REPLACE_WITH")) {
  fail("plugins.updater.pubkey in src-tauri/tauri.conf.json is still the placeholder. Put your updater public key there first.");
}

// One installer of each kind, with its .sig next to it.
function pick(dir, ext) {
  const full = join(bundleDir, dir);
  const files = existsSync(full) ? readdirSync(full).filter((f) => f.endsWith(ext)) : [];
  if (files.length !== 1) fail(`Expected exactly one ${ext} in ${full}, found ${files.length}.`);
  const file = join(full, files[0]);
  if (!existsSync(`${file}.sig`)) fail(`${file}.sig is missing. Is TAURI_SIGNING_PRIVATE_KEY set?`);
  return file;
}

mkdirSync(outDir, { recursive: true });

// GitHub rewrites spaces in asset names, so pick names that survive as-is.
function stage(file) {
  const name = basename(file).replace(/\s+/g, "-");
  copyFileSync(file, join(outDir, name));
  copyFileSync(`${file}.sig`, join(outDir, `${name}.sig`));
  return {
    url: `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(name)}`,
    signature: readFileSync(`${file}.sig`, "utf8").trim(),
  };
}

const nsis = stage(pick("nsis", "-setup.exe"));
const msi = stage(pick("msi", ".msi"));

const latest = {
  version,
  notes: "",
  pub_date: new Date().toISOString(),
  platforms: {
    // The updater looks for "<os>-<arch>-<installer>" first, then "<os>-<arch>".
    "windows-x86_64-nsis": nsis,
    "windows-x86_64-msi": msi,
    "windows-x86_64": nsis,
  },
};

writeFileSync(join(outDir, "latest.json"), JSON.stringify(latest, null, 2) + "\n");
console.log(`Wrote ${join(outDir, "latest.json")} for ${version}`);
