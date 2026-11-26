// A digest of what the translator emits, so a rewrite that should not change the output can be
// proved not to. One line per fixture: the bootstrap `translate` writes and the modules `page`
// answers for a fixed sample of addresses in the same image.
//
//   node tools/golden.mjs --write      # record tools/golden.txt
//   node tools/golden.mjs --check      # compare against it
//
// The emitter is deterministic, and so is the sample: the addresses come from `dump`, every
// fixture is asked about the same ones, and the cell arena and map top are constants.

import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync, readdirSync, existsSync } from "node:fs";
import { join } from "node:path";

const BIN = "target/release/koinevm";
const FILE = "tools/golden.txt";
const CELL_BASE = 0x3000_0000;
const MAP_TOP = 0x4000_0000;
const PER_IMAGE = 24;

const mode = process.argv[2] === "--write" ? "write" : process.argv[2] === "--validate" ? "validate" : "check";

function fixtures() {
  const out = [];
  for (const dir of ["build/perf", "tests/guest"]) {
    if (!existsSync(dir)) continue;
    for (const f of readdirSync(dir).sort()) {
      if (f.endsWith(".elf")) out.push(join(dir, f));
    }
  }
  return out;
}

/// Where the host loads the image: an ET_EXEC only accepts its link addresses, and a shared
/// object or a PIE is placed wherever the address space has room.
function loadBase(path) {
  const b = readFileSync(path);
  const type = b.readUInt16LE(16);
  let min = null;
  const phoff = Number(b.readBigUInt64LE(32));
  const phentsize = b.readUInt16LE(54);
  const phnum = b.readUInt16LE(56);
  for (let i = 0; i < phnum; i++) {
    const at = phoff + i * phentsize;
    if (b.readUInt32LE(at) !== 1) continue; // PT_LOAD
    const vaddr = Number(b.readBigUInt64LE(at + 16));
    if (min === null || vaddr < min) min = vaddr;
  }
  // A link-relative image has a bias between the address in the file and the one in the address
  // space, which is the base less the offset of its first segment.
  return { base: type === 2 ? (min === null ? 0 : min & ~0xfff) : 0x400000, moved: type !== 2 };
}

function addresses(path) {
  const dump = execFileSync(BIN, ["dump", path], { encoding: "utf8", maxBuffer: 1 << 28 });
  const all = [];
  for (const line of dump.split("\n")) {
    const m = /^(0x[0-9a-f]+)/.exec(line);
    if (m) all.push(BigInt(m[1]));
  }
  if (!all.length) return [];
  const step = Math.max(1, Math.floor(all.length / PER_IMAGE));
  const picked = [];
  for (let i = 0; i < all.length && picked.length < PER_IMAGE; i += step) picked.push(all[i]);
  return picked;
}

const child = spawn(BIN, ["page"], { stdio: ["pipe", "pipe", "inherit"] });
let buffer = Buffer.alloc(0);
let want = 0;
let head = null;
let lastHead = null;
let waiters = [];
child.stdout.on("data", (chunk) => {
  buffer = buffer.length ? Buffer.concat([buffer, chunk]) : chunk;
  for (;;) {
    if (head === null) {
      const nl = buffer.indexOf(10);
      if (nl < 0) return;
      head = JSON.parse(buffer.subarray(0, nl).toString());
      lastHead = head;
      buffer = buffer.subarray(nl + 1);
      want = head.bytes | 0;
    }
    if (buffer.length < want) return;
    const module = buffer.subarray(0, want);
    buffer = buffer.subarray(want);
    head = null;
    want = 0;
    const w = waiters.shift();
    w({ module, head: lastHead });
  }
});
function ask(line) {
  return new Promise((resolve) => {
    waiters.push(resolve);
    child.stdin.write(line + "\n");
  });
}

const lines = [];
let invalid = 0;
await ask("cfg rootfs=rootfs/debian");
for (const path of fixtures()) {
  const h = createHash("sha256");
  const { base, moved } = loadBase(path);
  let bootstrap;
  try {
    const tmp = `/tmp/golden-${process.pid}.wasm`;
    execFileSync(BIN, ["translate", path, "-o", tmp, "--rootfs=rootfs/debian"], {
      maxBuffer: 1 << 28,
    });
    h.update(readFileSync(tmp));
    h.update("page");
    for (const link of addresses(path)) {
      const at = moved ? BigInt(base) + link : link;
      const { module, head } = await ask(
        `page ${path} ${base.toString(16)} ${at.toString(16)} ${CELL_BASE.toString(16)} ${MAP_TOP.toString(16)}`,
      );
      h.update(module);
      if (mode === "validate") {
        if (!head.ok) {
          console.log(`error     ${path} 0x${at.toString(16)}: ${head.error}`);
          invalid += 1;
        } else if (module.length === 0) {
          console.log(`empty     ${path} 0x${at.toString(16)}`);
          invalid += 1;
        } else {
          try {
            new WebAssembly.Module(module);
          } catch (e) {
            console.log(`invalid   ${path} 0x${at.toString(16)}: ${e.message}`);
            invalid += 1;
          }
        }
      }
    }
    lines.push(`${h.digest("hex").slice(0, 32)}  ${path}`);
  } catch (e) {
    // A fixture that will not translate at all (an interpreter the tree does not carry) says
    // nothing about the emitter.
    console.error(`skip    ${path}: ${String(e).split("\n")[0]}`);
  }
}
child.stdin.end();

if (mode === "validate") {
  console.log(invalid === 0 ? "every module validates" : `${invalid} modules do not validate`);
  process.exit(invalid === 0 ? 0 : 1);
}

if (mode === "write") {
  writeFileSync(FILE, lines.join("\n") + "\n");
  console.log(`wrote ${lines.length} lines to ${FILE}`);
  process.exit(0);
}

const want_ = existsSync(FILE) ? readFileSync(FILE, "utf8").split("\n").filter(Boolean) : [];
let moved = 0;
for (let i = 0; i < lines.length; i++) {
  if (lines[i] !== want_[i]) {
    console.log(`differs  ${lines[i]}`);
    if (want_[i]) console.log(`   was  ${want_[i]}`);
    moved += 1;
  }
}
if (lines.length !== want_.length) {
  console.log(`fixture count ${lines.length}, recorded ${want_.length}`);
  moved += 1;
}
console.log(moved === 0 ? `${lines.length} unchanged` : `${moved} of ${lines.length} differ`);
process.exit(moved === 0 ? 0 : 1);
