// Host side of the koinevm PoC: loads a translated module, provides the kernel the guest talks to,
// runs it. KOINEVM_ROOTFS names the directory the guest sees as /.
//
// The Linux ABI contract lives in host/syscall.mjs. Everything here is the process boundary: read
// the metadata the translator wrote next to the module, instantiate, run from the entry with the
// initial stack, and report how the run ended.

import fs from "node:fs";
import { Translator } from "./host/pages.mjs";
import { Session } from "./host/session.mjs";
import { terminal } from "./host/files.mjs";

const wasmPath = process.argv[2];
if (!wasmPath) {
  console.error("usage: node run.mjs <module.wasm>");
  process.exit(2);
}

const meta = JSON.parse(fs.readFileSync(`${wasmPath}.json`, "utf8"));
const bytes = fs.readFileSync(wasmPath);

// `process.env.X` is a native getter and costs more than the syscall the switch guards, so every
// switch the guest's own path reads is read once, here.
const TRACE_WRITES = Boolean(process.env.KOINEVM_TRACE_WRITES);
const TRACE_SYSCALLS = Boolean(process.env.KOINEVM_TRACE_SYSCALLS);
const TRACE_PRINT = Boolean(process.env.KOINEVM_TRACE_PRINT);
const FAULT_BACKTRACE = Boolean(process.env.KOINEVM_FAULT_BACKTRACE);

let memory = null;
let kernel = null;

// Every report below reads the process the guest is in when it happens, so the hooks that make a
// process hand over the globals first.
function enter(proc) {
  memory = proc.memory;
  kernel = proc.kernel;
  ranges = kernel.space.images;
}

// The guest's state as the translator left it in the shadow: a run that stopped without a syscall
// says what it was doing here, and nothing else does.
function state() {
  const view = new DataView(memory.buffer);
  const regs = [];
  for (let i = 0; i < 31; i++) regs.push(view.getBigInt64(i * 8, true));
  return (
    `  pc=${where(Number(view.getBigUint64(0x108, true)))} sp=0x${view.getBigUint64(0xf8, true).toString(16)} ` +
    `nzcv=0x${view.getBigUint64(0x100, true).toString(16)} tp=0x${view.getBigUint64(0x110, true).toString(16)}\n` +
    `  ${regs.map((v, i) => `x${i}=0x${v.toString(16)}`).join(" ")}`
  );
}

/// The dispatch table read back after the run: one row per reason a slot exists, with how many of
/// them the dispatcher ever named. A module translated without --track-slots cannot answer the
/// second column, and says so rather than reporting every slot as unused.
function census(proc) {
  const mach = proc.mach;
  const tracked = proc.meta.track_slots === 1;
  const rows = mach.census();
  const names = proc.meta.slot_categories ?? [];
  let total = 0;
  let used = 0;
  const lines = [];
  for (const cat of [...rows.keys()].sort((a, b) => a - b)) {
    const row = rows.get(cat);
    total += row.total;
    used += row.used;
    lines.push(
      `  ${(names[cat] ?? `category ${cat}`).padEnd(16)} ${String(row.used).padStart(9)}/${String(row.total).padStart(9)}`,
    );
  }
  console.error(
    `dispatch slots, used of held, ${mach.slots} slots at 0x${mach.base.toString(16)}` +
      (tracked ? "" : " (module has no --track-slots, the first column is zero by construction)"),
  );
  for (const line of lines) console.error(line);
  console.error(`  ${"all".padEnd(16)} ${String(used).padStart(9)}/${String(total).padStart(9)}`);
  console.error(`  ${mach.misses} pcs had no slot and were translated as a page`);
}

// The last `n` dispatched pcs, which a module translated with --trace keeps in a ring.
function ring(n) {
  const view = new DataView(memory.buffer);
  const idx = view.getInt32(0x1fc, true);
  const pcs = [];
  for (let k = Math.max(0, idx - n); k < idx; k++) {
    pcs.push(view.getInt32(0x200 + (k & 255) * 4, true) >>> 0);
  }
  return pcs;
}

/// A guest access the pages did not allow, or an address that is not memory at all. It is a fault
/// and not a report: the process is the one the kernel would have killed, and the state it was in
/// is worth printing only when the runtime is asked for it.
class GuestFault {
  constructor(kind, addr, at) {
    this.kind = kind;
    this.addr = Number(BigInt.asUintN(64, addr));
    this.at = at >>> 0;
  }
}

/// The signal a fault raises, and what to call it in a report.
function faultOf(kind) {
  switch (kind) {
    case 1: return { signal: 11, what: "an address past the end of memory" };
    case 2: return { signal: 11, what: "a stack pointer outside its mapping" };
    case 4: return { signal: 11, what: "a load from a page that is not mapped" };
    case 5: return { signal: 11, what: "a store to a page that is not writable" };
    case 6: return { signal: 11, what: "execution of a page that is not executable" };
    default: return null;
  }
}

function trap(kind, addr, at) {
  // The address is a 64-bit guest address: a load whose base went wrong carries the high half, and
  // truncating it to 32 bits reports an address that is inside the image.
  const at64 = BigInt.asUintN(64, addr);
  throw new Error(
    `guest pc trail: ${ring(24).map(where).join(" -> ")}\n` +
      `guest trap ${Number(kind)} at address 0x${at64.toString(16)}` +
      (at64 < 1n << 32n ? ` (${where(Number(at64))})` : "") +
      ` from ${where(at >>> 0)}\n` +
      state() +
      "\n" + backtrace() +
      memory_dump(),
  );
}

// The instruction history a module translated with --trace leaves in the host: the ring in memory
// records dispatched blocks, and a wrong value needs the instructions that made it. A ring rather
// than a growing array, because removing the oldest entry of a million-element array copies it,
// and that costs a memmove per instruction.
const recent = new Int32Array(1 << 20);
const recentMask = recent.length - 1;
let recentLen = 0;
function recentAdd(pc) {
  recent[recentLen++ & recentMask] = pc;
}
/** The last `n` pcs, oldest first. */
function recentTail(n) {
  const count = Math.min(recentLen, recent.length, n);
  const out = new Array(count);
  for (let k = 0; k < count; k++) out[k] = recent[(recentLen - count + k) & recentMask];
  return out;
}
// KOINEVM_TRACE_PRINT prints the state *before* each instruction, which is what the translator wrote
// to the shadow: pc, packed NZCV and the registers named in KOINEVM_TRACE_REGS.
const traceRegs = (process.env.KOINEVM_TRACE_REGS || "8").split(",").map(Number);
// KOINEVM_WATCH_PC=0xADDR[:SKIP[:MAX]],... KOINEVM_WATCH_DUMP=0xADDR:LEN,... or xN+0xNN:LEN reads guest memory
// the time that instruction runs, once the first SKIP hits have gone by, MAX of them at most. Each hit
// also reports the call chain the frame pointers describe, because the caller is what says which call
// this is. An address is absolute, or `image+0xNN` for an offset inside the image whose path holds
// `image`, which is how a shared object's own code gets named before the load address of the run is
// known.
const watches = (process.env.KOINEVM_WATCH_PC || "")
  .split(",")
  .filter(Boolean)
  .map((s) => {
    const [at, skip, max] = s.split(":");
    const img = /^(.+)\+0x([0-9a-f]+)$/.exec(at);
    return {
      image: img ? img[1] : null,
      at: img ? parseInt(img[2], 16) : parseInt(at, 16),
      pc: img ? null : parseInt(at, 16),
      skip: skip ? parseInt(skip, 10) : 0,
      max: max ? parseInt(max, 10) : Infinity,
      hits: 0,
    };
  });
function watchAddress(w) {
  if (w.pc !== null) return w.pc;
  for (const m of ranges) if (m.host.includes(w.image)) return (w.pc = m.base + w.at);
  return NaN;
}
const watchVecRegs = (process.env.KOINEVM_WATCH_VREGS || "0,1").split(",").filter(Boolean).map(Number);
// A dump address is absolute, `sp+0xNN`, or a register plus an offset, because the frame a value
// lives in is only known once the run is there.
const watchRanges = (process.env.KOINEVM_WATCH_DUMP || "")
  .split(",")
  .filter(Boolean)
  .map((s) => {
    const [at, len] = s.split(":");
    const m = /^(sp|x(\d+))(?:(\+|-)(0x[0-9a-f]+))?$/.exec(at);
    const range = m
      ? { reg: m[1] === "sp" ? -1 : Number(m[2]), off: m[4] ? (m[3] === "-" ? -1 : 1) * parseInt(m[4], 16) : 0 }
      : { reg: null, at: parseInt(at, 16), off: 0 };
    return { ...range, len: parseInt(len, 16) };
  });

function dumpAddress({ reg, at, off }) {
  const view = new DataView(memory.buffer);
  if (reg === null) return at + off;
  return Number(view.getBigUint64((reg < 0 ? 0xf8 : reg * 8), true)) + off;
}
// KOINEVM_WATCH_MEM=0xADDR reports the instruction after which those eight bytes change, which is
// the only way to find what wrote to a guest address.
const watchMem = process.env.KOINEVM_WATCH_MEM ? parseInt(process.env.KOINEVM_WATCH_MEM, 16) : null;
let watchedValue = null;
function watchWrite(pc) {
  const bytes = kernel.read(watchMem, 8);
  if (bytes === null) return;
  const value = bytes.readBigUInt64LE(0);
  if (watchedValue === null) watchedValue = value;
  else if (value !== watchedValue) {
    console.error(
      `write 0x${watchMem.toString(16)}: 0x${watchedValue.toString(16)} -> 0x${value.toString(16)} at pc 0x${pc.toString(16)}`,
    );
    watchedValue = value;
  }
}
function watch(pc) {
  if (watchMem !== null) watchWrite(pc);
  for (const w of watches) {
    if (watchAddress(w) !== pc) continue;
    if (w.hits++ < w.skip) continue;
    if (w.hits > w.skip + w.max) continue;
    report(pc);
  }
}

// Which image a guest address is in, so a report names code instead of an address.
let ranges = [];
function where(pc) {
  for (const m of ranges) {
    if (pc >= m.lo && pc < m.hi) {
      return `${m.host.split("/").pop()}+0x${(pc - m.base).toString(16)}`;
    }
  }
  return `0x${pc.toString(16)}`;
}

// The frame-pointer chain the guest keeps: x29 holds the caller's x29, and the word above it the
// return address, which is how a wrapped `bl` can still be named.
function backtrace() {
  const view = new DataView(memory.buffer);
  const word = (at) => {
    const bytes = kernel.read(at, 8);
    return bytes === null ? 0 : Number(bytes.readBigUInt64LE(0));
  };
  const fps = [word(29 * 8)];
  let fp = fps[0];
  for (let depth = 1; depth < 32; depth++) {
    if (fp <= 0x1000) break;
    const next = word(fp);
    fps.push(next);
    if (next <= fp) break;
    fp = next;
  }
  const lines = [`  #0 at ${where(Number(view.getBigUint64(0x108, true)))} lr=${where(word(30 * 8))}`];
  for (let depth = 1; depth < fps.length; depth++) {
    const at = fps[depth - 1];
    if (at <= 0x1000) break;
    const ret = word(at + 8);
    lines.push(`  #${depth} from ${where(ret)}`);
    if (ret === 0) break;
  }
  return lines.join("\n");
}

// A guest string, when the word it starts at is plausibly one, so an argument that is a format
// string reads as text.
function cstr(at) {
  if (at < 0x1000) return null;
  const bytes = kernel.read(at, 200);
  if (bytes === null) return null;
  const end = bytes.indexOf(0);
  if (end < 0) return null;
  const text = bytes.subarray(0, end);
  const printable = text.every((b) => b === 9 || b === 10 || (b >= 32 && b < 127));
  return printable ? JSON.stringify(text.toString("latin1")) : null;
}

const ARM_RING = Number(process.env.KOINEVM_LAST || 24);
// Where the time went in the last `n` instructions, which is how a loop this large shows itself.
function hot(n) {
  const counts = new Map();
  for (const pc of recentTail(n)) counts.set(pc, (counts.get(pc) ?? 0) + 1);
  return [...counts]
    .sort((a, b) => b[1] - a[1])
    .slice(0, 6)
    .map(([pc, c]) => `${where(pc)} x${c}`)
    .join(", ");
}

// The memory named by KOINEVM_WATCH_DUMP, for a report of any kind.
function memory_dump() {
  let out = "";
  for (const range of watchRanges) {
    const from = dumpAddress(range);
    const slice = kernel.read(from, range.len);
    if (slice === null) continue;
    out += `\n  mem 0x${from.toString(16)}: ${slice.toString("hex")} ${JSON.stringify(slice.toString("latin1"))}`;
  }
  return out;
}

function report(pc) {
  const view = new DataView(memory.buffer);
  const args = [];
  for (let i = 0; i < 8; i++) args.push(view.getBigUint64(i * 8, true));
  console.error(`watch at ${where(pc)} hit ${watches.find((w) => w.pc === pc).hits} sp=0x${view.getBigUint64(0xf8, true).toString(16)}`);
  console.error(`  ${args.map((v, i) => `x${i}=0x${v.toString(16)}`).join(" ")}`);
  for (let i = 0; i < 6; i++) {
    const text = cstr(Number(args[i]));
    if (text !== null) console.error(`  x${i} -> ${text}`);
  }
  for (const range of watchRanges) {
    const from = dumpAddress(range);
    const slice = kernel.read(from, range.len);
    if (slice === null) continue;
    console.error(`  mem 0x${from.toString(16)}: ${slice.toString("hex")} ${JSON.stringify(slice.toString("latin1"))}`);
  }
  console.error(state());
  // The FP argument and result of a conversion is what a report of the integer registers leaves out.
  const vecs = [];
  for (const r of watchVecRegs) {
    const off = 0x600 + r * 16;
    vecs.push(
      `v${r}=[${view.getFloat64(off, true)}, ${view.getFloat32(off, true)}f32]` +
        ` 0x${view.getBigUint64(off, true).toString(16)}:${view.getBigUint64(off + 8, true).toString(16)}`,
    );
  }
  console.error(`  ${vecs.join(" ")}`);
  console.error(backtrace());
  console.error(`  ring ${ring(40).map(where).join(" -> ")}`);
  console.error(`  last ${recentTail(ARM_RING).map(where).join(" -> ")}`);
}
// KOINEVM_HEARTBEAT=SECONDS reports where the guest is every so often, and KOINEVM_SPIN=N where one
// instruction has run N times in the last few thousand. Both exist because the wasm call does not
// return while a guest spins, so this hook is the only place the host sees it at all.
const spin = process.env.KOINEVM_SPIN ? Number(process.env.KOINEVM_SPIN) : 0;
const heartbeat = process.env.KOINEVM_HEARTBEAT ? Number(process.env.KOINEVM_HEARTBEAT) * 1000 : 0;
const startedAt = Date.now();
let beat = startedAt;
let ticks = 0;
const spins = new Map();
function trace2(pc, sp) {
  const at = pc >>> 0;
  recentAdd(at);
  if (spin) {
    spins.set(at, (spins.get(at) ?? 0) + 1);
    if (recentLen > 4096) {
      const old = recent[(recentLen - 4097) & recentMask];
      spins.set(old, spins.get(old) - 1);
    }
    const n = spins.get(at);
    if (n > spin) {
      const window = Math.min(recentLen, recent.length);
      throw new Error(
        `spin: ${where(at)} ran ${n} times in ${window} instructions\n` +
          state() +
          "\n" + backtrace() +
          memory_dump() +
          `\n  trail ${recentTail(32).map(where).join(" -> ")}`,
      );
    }
  }
  if (heartbeat && (++ticks & 0xfff) === 0 && Date.now() - beat > heartbeat) {
    beat = Date.now();
    console.error(
      `heartbeat ${((beat - startedAt) / 1000).toFixed(0)}s at ${where(at)} 0x${at.toString(16)}` +
        `\n  trail ${recentTail(16).map(where).join(" -> ")}` +
        "\n" + backtrace() +
        "\n" + state() +
        "\n  hot " + hot(4096),
    );
  }
  watch(at);
  if (!TRACE_PRINT) return;
  const view = new DataView(memory.buffer);
  const regs = traceRegs.map((r) => `x${r}=0x${view.getBigUint64(r * 8, true).toString(16)}`);
  const nzcv = view.getBigUint64(0x100, true);
  console.log(`0x${(pc >>> 0).toString(16)} nzcv=0x${nzcv.toString(16)} sp=0x${BigInt.asUintN(64, sp).toString(16)} ${regs.join(" ")}`);
}

// KOINEVM_TRACE_SYSCALL_CHAIN=206,64 names the guest call chain that made those syscalls, which is
// how a call into a library that ends in a syscall is traced back to the code that asked for it.
const chain = new Set((process.env.KOINEVM_TRACE_SYSCALL_CHAIN || "").split(",").filter(Boolean).map(Number));
// The three calls the guest makes into the host, bound to one process: a fork has its own memory
// and its own kernel, and the same module bytes instantiated a second time.
function makeImports(proc) {
  // A syscall's answer is two wasm results, so JS has to hand back two values and the only way is
  // an array. One array per process, written and returned again: nothing here holds it past the
  // return, and a syscall cannot be re-entered while it runs.
  const pair = [0n, 0];
  return {
    syscall: (nr, a0, a1, a2, a3, a4, a5) => {
      enter(proc);
      if (TRACE_WRITES && nr === 64) {
        const bytes = kernel.read(a1, Number(a2));
        const hex = bytes ? Buffer.from(bytes).toString("hex") : "?";
        const text = bytes ? JSON.stringify(Buffer.from(bytes).toString("latin1")) : "";
        console.error(`write fd=${a0} n=${a2} ${hex} ${text}`);
      }
      if (TRACE_SYSCALLS) {
        const view = new DataView(memory.buffer);
        const pc = Number(view.getBigUint64(0xf8 + 16, true));
        const args = [a0, a1, a2, a3, a4, a5].map((v) => `0x${BigInt(v).toString(16)}`).join(" ");
        console.error(`syscall ${nr} from ${where(pc)}: ${args}`);
        // The pc is inside a library that the guest called, so the chain is what names the caller.
        if (chain.has(nr)) console.error(backtrace());
      }
      // No clock here: what the kernel does for the guest is charged once, by the scheduler, and a
      // syscall answered inside wasm never leaves the run the whole of which is already charged.
      const answer = kernel.call(nr, a0, a1, a2, a3, a4, a5);
      // A BigInt is an answer the wasm can use as x0, and it arrives without an allocation: most
      // handlers return one.
      if (typeof answer === "bigint") {
        pair[0] = answer;
        pair[1] = 0;
        return pair;
      }
      if (Array.isArray(answer)) {
        pair[0] = answer[0];
        pair[1] = answer[1];
        return pair;
      }
      // The host has to act, which it cannot do from inside this call: the run returns and the
      // scheduler resumes it with x0 holding the answer.
      kernel.pending = answer.host;
      pair[0] = 0n;
      pair[1] = 1;
      return pair;
    },
    poll: () => {
      enter(proc);
      const mark = proc.usage.mark();
      const answer = session.pollPoint(proc);
      proc.usage.charge(mark);
      return answer;
    },
    // `clock_gettime`, on the path a program that reads a clock takes millions of times. Nothing
    // here allocates: the two words go straight into the guest's `timespec`, and the answer is an
    // errno the emitter can test. A clock this cannot fill, or a `timespec` the guest may not write,
    // is -EFAULT and the syscall path answers it properly.
    clock: (id, ts) => {
      const at = Number(ts);
      const clk = id & 7;
      const ms = clk === 0 || clk === 5 ? Date.now() : performance.now();
      const sec = Math.floor(ms / 1000);
      let nsec = Math.round((ms - sec * 1000) * 1e6);
      const view = proc.mach.view;
      if (nsec >= 1e9) {
        view.setUint32(at, (sec + 1) % 4294967296, true);
        view.setUint32(at + 8, nsec - 1e9, true);
      } else {
        view.setUint32(at, sec % 4294967296, true);
        view.setUint32(at + 8, nsec, true);
      }
      view.setUint32(at + 4, (sec - (sec % 4294967296)) / 4294967296, true);
      view.setUint32(at + 12, 0, true);
      return 0;
    },
    trap: (kind, addr, at) => {
      enter(proc);
      const fault = faultOf(Number(kind));
      if (!fault) trap(kind, addr, at);
      if (FAULT_BACKTRACE) {
        console.error(`fault ${fault.what} at 0x${BigInt.asUintN(64, addr).toString(16)}`);
        const regs = new DataView(memory.buffer);
        const line = [];
        for (let r = 0; r < 33; r++) {
          line.push(`x${r}=0x${regs.getBigUint64(r * 8, true).toString(16)}`);
          if (line.length === 8) {
            console.error(`  ${line.join(" ")}`);
            line.length = 0;
          }
        }
        if (line.length) console.error(`  ${line.join(" ")}`);
        console.error(`  nzcv=0x${regs.getBigUint64(0x100, true).toString(16)}`);
        const words = [];
        for (let k = -4; k < 8; k++) {
          const bytes = kernel.read(Number(at) + k * 4, 4);
          words.push(bytes === null ? "?" : Number(bytes.readUInt32LE(0)).toString(16).padStart(8, "0"));
        }
        console.error(`  code ${words.join(" ")}`);
        console.error(backtrace());
        for (const m of ranges) {
          console.error(
            `  image ${m.host} lo=0x${m.lo.toString(16)} hi=0x${m.hi.toString(16)} base=0x${m.base.toString(16)}`,
          );
        }
      }
      const f = new GuestFault(Number(kind), addr, at);
      Object.assign(f, fault);
      throw f;
    },
    trace2: (pc, sp) => {
      enter(proc);
      trace2(pc, sp);
    },
  };
}

const module = new WebAssembly.Module(bytes);

const rootfs = process.env.KOINEVM_ROOTFS;
const translator = new Translator(process.env.KOINEVM_TRANSLATOR || "./target/release/koinevm");
const configured = await translator.configure({
  bounds: meta.bounds === 1,
  trace: meta.trace === 1,
  traceLoops: meta.trace_loops === 1,
  memPages: meta.mem_pages,
  rootfs,
});
if (!configured.ok) {
  console.error(`koinevm: translator did not start: ${configured.error}`);
  process.exit(1);
}
// The module the run starts from took the bottom of the arena with its cells and the top of it with
// its maps, so a page translated later starts above one and below the other. A bootstrap module is
// translated lazily and took neither, which makes this zero for every run there is today.
translator.cellTail += (meta.links?.length ?? 0) * 4;
translator.mapTail -= meta.maps ?? 0;

const session = new Session({ translator, rootfs, makeImports });
const root = session.spawn({ module, meta });
enter(root);
if (process.env.KOINEVM_DUMP_STACK) {
  const at = Number(BigInt(meta.sp));
  for (let i = 0; i < 16; i++) {
    const bytes = kernel.read(at + i * 8, 8);
    if (bytes === null) break;
    console.error(`sp+${i * 8}: 0x${bytes.readBigUInt64LE(0).toString(16)} ${JSON.stringify(bytes.toString("latin1"))}`);
  }
}

// The console: a guest that reads fd 0 waits on the host's own input, which node delivers while
// the scheduler waits for something. Off by default, because a test that runs a program which reads
// its input would otherwise wait for a line nobody is going to type.
if (process.env.KOINEVM_CONSOLE) {
  terminal.live = true;
  // The host's terminal is in raw mode for the whole session: this process is the one holding it, so
  // a cooked terminal would do the line discipline for a guest that asked to do it itself, and its
  // interrupt character would end this process instead of the command the guest is running.
  terminal.viaTty = Boolean(process.stdin.isTTY);
  if (process.stdin.isTTY) process.stdin.setRawMode(true);
  terminal.onSignal = (sig) => session.interrupt(sig);
  process.stdin.on("data", (chunk) => {
    terminal.feed(chunk);
    session.poll();
  });
  process.stdin.on("end", () => {
    terminal.closed = true;
    session.poll();
  });
  process.stdin.resume();
  // Leaving the terminal raw would follow the shell back to the prompt it was started from.
  process.on("exit", () => {
    if (process.stdin.isTTY) process.stdin.setRawMode(false);
  });
}

const started = process.hrtime.bigint();
const code = await session.run();
const elapsed = process.hrtime.bigint();
translator.stop();
if (code === 4) {
  console.error(`watchdog: still running after ${process.env.KOINEVM_WATCHDOG}s`);
  console.error(`  last pcs: ${ring(32).map(where).join(" -> ")}`);
  console.error(state());
  process.exit(4);
}
if (process.env.KOINEVM_TIME) {
  console.error(`guest run ${Number(elapsed - started) / 1e6} ms`);
}
// Where the time went: the guest's own translated code, this kernel's work inside a syscall, and
// what neither is charged for, which is a page being translated and a module compiled. `real` is
// the whole session, so the difference is what the wall clock paid for code that did not exist yet.
if (process.env.KOINEVM_USAGE) {
  const u = session.root.usage;
  const mach = session.root.mach;
  const ms = (ns) => (ns / 1e6).toFixed(1);
  console.error(
    `usage: user ${ms(u.user)} ms, sys ${ms(u.sys)} ms, ` +
      `wall ${ms(Number(elapsed - started))} ms, translation ${ms(Number(elapsed - started) - u.user - u.sys)} ms`,
  );
  // A miss's phases are already in milliseconds, from `performance.now`.
  const spent = (t) => t.toFixed(1);
  console.error(
    `  ${mach.misses} page translations: ${spent(mach.phases[0])} ms finding the image, ` +
      `${spent(mach.phases[1])} ms in the translator, ${spent(mach.phases[2])} ms compiling, ` +
      `${spent(mach.phases[3])} ms installing`,
  );
}
// Which dispatch slots the run really used, by why each one exists: a translated module carries the
// reason in the slot's pad word, and `--track-slots` leaves a mark in the ones the dispatcher named.
if (process.env.KOINEVM_CENSUS) census(root);

process.exit(code);
