#!/usr/bin/env node
// Prints the cargo package flags for the tests a change affects.
//
//   node scripts/affected-crates.mjs <file>...          changed files as arguments
//   node scripts/affected-crates.mjs @<list-file>       one changed file per line
//   ... | node scripts/affected-crates.mjs -            same, from standard input
//   node scripts/affected-crates.mjs --cargo-test ...   run `cargo test` on them
//
// Output is `-p a -p b ...`: every workspace crate that owns a changed file, plus every
// workspace crate that depends on one (normal, dev and build dependencies, all features).
// It is `--workspace` when a changed file belongs to no crate (Cargo.toml, Cargo.lock,
// rust-toolchain.toml, testdata, CI files, ...) or when the list is empty. Files that only
// other crates' tests read are mapped by EXTRA below.
//
// The merge-round full suite does not use this: it always runs the whole workspace.
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, relative, resolve } from "node:path";

// Folders outside any crate whose files only some crates' tests read: path prefix -> crates
// that must be tested (their dependents are added as for any other crate).
const EXTRA = [
  // The docs crate builds the site from docs/ and checks generated tables, llms.txt and the skill.
  { prefix: "docs/", crates: ["qulight-docs"] },
  { prefix: "skills/", crates: ["qulight-docs"] },
  // The api crate compares its OpenAPI output with the committed file.
  { prefix: "docs/openapi.json", crates: ["qulight-api"] },
  // The docs crate embeds the UI icon.
  { prefix: "crates/qulight-ui/assets/", crates: ["qulight-docs"] },
];

const argv = process.argv.slice(2);
const runTests = argv[0] === "--cargo-test";
const inputs = runTests ? argv.slice(1) : argv;

const cargo =
  process.env.CARGO ??
  [join(homedir(), ".cargo", "bin", "cargo.exe"), join(homedir(), ".cargo", "bin", "cargo")].find(existsSync) ??
  "cargo";

const meta = JSON.parse(
  execFileSync(cargo, ["metadata", "--format-version", "1", "--all-features", "--locked", "--offline"], {
    maxBuffer: 256 * 1024 * 1024,
    encoding: "utf8",
  }),
);
const root = meta.workspace_root.replaceAll("\\", "/");
const members = new Set(meta.workspace_members);
const byId = new Map(meta.packages.filter((p) => members.has(p.id)).map((p) => [p.id, p]));
const dirOf = (p) => relative(root, resolve(p.manifest_path, "..")).replaceAll("\\", "/");
const dirs = [...byId.values()].map((p) => ({ name: p.name, dir: dirOf(p) }));

// Reverse dependency map among workspace members.
const dependents = new Map([...byId.values()].map((p) => [p.name, new Set()]));
for (const node of meta.resolve.nodes) {
  const from = byId.get(node.id);
  if (!from) continue;
  for (const dep of node.deps) {
    const to = byId.get(dep.pkg);
    if (to) dependents.get(to.name).add(from.name);
  }
}

const files = [];
for (const arg of inputs) {
  if (arg === "-") {
    files.push(...readFileSync(0, "utf8").split(/\r?\n/));
  } else if (arg.startsWith("@")) {
    files.push(...readFileSync(arg.slice(1), "utf8").split(/\r?\n/));
  } else {
    files.push(arg);
  }
}
const changed = files
  .map((f) => f.trim().replaceAll("\\", "/"))
  .filter(Boolean)
  .map((f) => (/^([a-zA-Z]:)?\//.test(f) ? relative(root, f).replaceAll("\\", "/") : f.replace(/^\.\//, "")));

let all = changed.length === 0;
const hit = new Set();
for (const file of changed) {
  const owner = dirs
    .filter((d) => file.startsWith(d.dir + "/"))
    .sort((a, b) => b.dir.length - a.dir.length)[0];
  const extra = EXTRA.filter((e) => file.startsWith(e.prefix));
  if (owner) hit.add(owner.name);
  for (const e of extra) for (const c of e.crates) hit.add(c);
  if (!owner && extra.length === 0) all = true;
}

let args;
if (all) {
  args = ["--workspace"];
} else {
  const seen = new Set();
  const todo = [...hit];
  while (todo.length) {
    const name = todo.pop();
    if (seen.has(name)) continue;
    seen.add(name);
    todo.push(...(dependents.get(name) ?? []));
  }
  args = [...seen].sort().flatMap((n) => ["-p", n]);
}

if (!runTests) {
  console.log(args.join(" "));
} else {
  console.log(`affected-crates: cargo test ${args.join(" ")}`);
  const r = spawnSync(cargo, ["test", ...args, "--all-features", "--locked"], { stdio: "inherit" });
  process.exit(r.status ?? 1);
}
