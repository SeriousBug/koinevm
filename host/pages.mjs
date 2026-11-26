// Translation on demand, host side.
//
// The translator emits the program, and then only the code that runs. A jump into a library page
// nothing has translated stops the run loop with the pc in the shadow; this asks the translator for
// that page, puts the module's regions in the running image's table, records where each block starts
// in its dispatch table, and resumes the same run.

import { spawn } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { PTE } from "./addressspace.mjs";

/// Distinguishes the module files of one host from another's, since they share a temporary folder.
let imageSerial = 0;

const SHADOW_PC = 0x108;
/// The translations a run makes, in order, for `tools/replay-page.mjs` to time on their own:
/// `KOINEVM_DUMP_REQUESTS=<file>`. The configuration goes first, so a replay asks the translator
/// for what the run asked for.
const dumped = [];
process.on("exit", () => {
  const file = process.env.KOINEVM_DUMP_REQUESTS;
  if (file && dumped.length) writeFileSync(file, dumped.join(""));
});
/// One helper per access shape, which the image exports and a page module imports: `N_ACCESS` in
/// src/emit.rs.
const ACCESS_HELPERS = 23;
/// x0..x30, sp and nzcv, then v0..v31: `NR` and `NVEC` in src/emit.rs.
const REG_INT = 33;
const REG_VEC = 32;
const TABLE_SLOT = 16;
/// The arena the static-call cells and the dispatch maps of a translation take: `LINK_BASE` and
/// `LINK_END` in src/emit.rs. The cells rise from the bottom and the maps fall from the top, and a
/// translation is what their distance has left.
const LINK_BASE = 0x3000_0000;
const LINK_END = 0x4000_0000;
/// Where the dispatch arena ends: `TABLE_MAX_SLOTS` in src/emit.rs leaves the cell range untouched.
const TABLE_ARENA_END = LINK_BASE;
/// Bits of a dispatch word's payload the block index takes, and therefore the bits a region slot has
/// above it: `BLOCK_BITS` in src/emit.rs.
const BLOCK_BITS = 12;
/// The conventions this host shares with a module besides the table's: `ABI` in src/emit.rs.
const ABI = 4;
/// Where a slot's category and used flag sit in its pad word: `SLOT_CATEGORY` in src/emit.rs.
const SLOT_CATEGORY = 4;
const SLOT_USED = 5;
/// The two categories a page translated while the guest runs contributes: the address that asked for
/// the page, and the rest of its blocks. The translator names all of them, and the module carries
/// the names for the census to print.
const CAT_PAGE_TARGET = 7;
const CAT_PAGE_OTHER = 8;
const SLOT_MAX = (1 << (32 - BLOCK_BITS)) - 1;

/// The pages translated for one image generation, as modules: the same image at the same base
/// always translates to the same bytes, and a fork or a second run must not pay for it again.
const pageModules = new Map();

/// What a fork shares with its parent: the region slots of the dispatch table, which are baked
/// into the guest's memory and therefore into the copy the child starts from, and the page module
/// each one came from. An exec starts a new lineage, because its dispatch table starts over.
export class Lineage {
  constructor(initialSlots) {
    this.slots = initialSlots;
    this.slotOf = new Map();
  }
}

/// The translator, kept alive: a page costs one request, and the process is not restarted for it.
///
/// An answer is a line of JSON and, when the line names a `bytes` count, that many bytes of module
/// after it. The bytes stay binary: a page's module is tens of kilobytes, and a hex string of it is
/// the part of a translation that costs the most on both sides of the pipe.
export class Translator {
  constructor(bin) {
    this.child = spawn(bin, ["page"], { stdio: ["pipe", "pipe", "inherit"] });
    this.pending = [];
    this.buffer = Buffer.alloc(0);
    this.expect = 0;
    this.head = null;
    this.dead = null;
    this.cellTail = LINK_BASE;
    this.mapTail = LINK_END;
    /// Which pcs each page has been translated for, by image: a page entered a second time emits
    /// only the region that entry reaches, because every earlier one already runs.
    this.served = new Map();
    this.pageQueue = Promise.resolve();
    this.child.stdout.on("data", (chunk) => {
      this.buffer = this.buffer.length ? Buffer.concat([this.buffer, chunk]) : chunk;
      this.pump();
    });
    this.child.on("exit", (code) => {
      this.dead = code;
      for (const resolve of this.pending.splice(0)) resolve({ ok: false, error: `translator exited ${code}` });
    });
  }

  /// Take `n` bytes off the front of what has arrived.
  take(n) {
    const out = this.buffer.subarray(0, n);
    this.buffer = n === this.buffer.length ? Buffer.alloc(0) : this.buffer.subarray(n);
    return out;
  }

  pump() {
    for (;;) {
      if (this.head !== null) {
        if (this.buffer.length < this.expect) return;
        const reply = this.head;
        reply.wasm = this.take(this.expect);
        this.head = null;
        this.expect = 0;
        const resolve = this.pending.shift();
        if (resolve) resolve(reply);
        continue;
      }
      const nl = this.buffer.indexOf(0x0a);
      if (nl < 0) return;
      const reply = JSON.parse(this.take(nl).toString("utf8"));
      this.take(1);
      if (reply.bytes > 0) {
        this.head = reply;
        this.expect = reply.bytes;
        continue;
      }
      const resolve = this.pending.shift();
      if (resolve) resolve(reply);
    }
  }

  ask(request) {
    if (this.dead !== null) return Promise.resolve({ ok: false, error: "translator is gone" });
    if (process.env.KOINEVM_DUMP_REQUESTS && (request.startsWith("page ") || request.startsWith("cfg "))) {
      dumped.push(request + "\n");
    }
    return new Promise((resolve) => {
      this.pending.push(resolve);
      this.child.stdin.write(request + "\n");
    });
  }

  configure({ bounds, trace, traceLoops, memPages, rootfs }) {
    const root = rootfs ? rootfs : "-";
    return this.ask(
      `cfg bounds=${bounds ? "check" : "trust"} trace=${trace ? 1 : 0} trace-loops=${traceLoops ? 1 : 0}` +
        ` mem-pages=${memPages} rootfs=${root}`,
    );
  }

  page(image, base, at, bytes = null) {
    // The page bytes take a field of their own, `-` when the file is what the page holds, because
    // what follows them is the list of entries this page was already translated for.
    let tail = bytes ? ` ${bytes}` : "";
    // No image is a page the guest generated: the bytes it holds are the whole of what there is.
    const from = image || "-";
    const where = image ? base.toString(16) : "0";
    // Cell addresses are baked into the module, so requests share neither a range nor an allocation
    // in progress. The answer says how much of the arena its call sites actually used.
    const run = async () => {
      const cellBase = this.cellTail;
      const mapTop = this.mapTail;
      // Every pc this page was translated for before: a region already starts at each one in a
      // module the host installed, and emitting them again is what makes a page that is entered
      // twice cost twice.
      const served = this.served.get(image || "")?.get(at & ~0xfff);
      const done = served && served.size ? ` done=${[...served].map((pc) => pc.toString(16)).join(",")}` : "";
      if (done && !tail) tail = " -";
      const answer = await this.ask(
        `page ${from} ${where} ${at.toString(16)} ` +
          `${cellBase.toString(16)} ${mapTop.toString(16)}${tail}${done}`,
      );
      if (answer.ok) {
        const cells = answer.cells ?? 0;
        const maps = answer.maps ?? 0;
        if (process.env.KOINEVM_TRACE_ARENA) {
          const up = this.cellTail - LINK_BASE;
          const down = LINK_END - this.mapTail;
          console.error(
            `arena 0x${at.toString(16)}: ${cells} cells bytes, ${maps} map bytes, of ${up}+${down}`,
          );
        }
        // Cells rise from the bottom of the arena and maps fall from the top: a translation of a
        // page keeps what it took, because the code it translated may still be running, so the
        // arena is spent when the two cursors meet.
        if (cellBase + cells > mapTop - maps) {
          return { ok: false, error: "link-cell arena exhausted" };
        }
        this.cellTail = cellBase + cells;
        this.mapTail = mapTop - maps;
        let byPage = this.served.get(image || "");
        if (!byPage) this.served.set(image || "", (byPage = new Map()));
        const page = at & ~0xfff;
        let pcs = byPage.get(page);
        if (!pcs) byPage.set(page, (pcs = new Set()));
        pcs.add(at);
      }
      return answer;
    };
    const result = this.pageQueue.then(run);
    this.pageQueue = result.then(
      () => {},
      () => {},
    );
    return result;
  }

  /// A whole image, which is what `execve` needs: the program, its loader, and the stack built for
  /// the arguments it was given. The module comes back in a file rather than in the answer, because
  /// a program the size of `cc1` translates to more wasm than a line of hex can carry.
  async image(path, argv, envp) {
    const hex = (bytes) => (bytes.length ? Buffer.from(bytes).toString("hex") : "-");
    const args = [...argv.map(hex), String(envp.length), ...envp.map(hex)].join(" ");
    const out = join(tmpdir(), `koinevm-image-${process.pid}-${(imageSerial += 1)}.wasm`);
    const answer = await this.ask(
      `image ${path} ${out} ${this.cellTail.toString(16)} ${this.mapTail.toString(16)} ${argv.length} ${args}`,
    );
    if (!answer.ok) return answer;
    try {
      answer.wasm = readFileSync(out);
    } finally {
      rmSync(out, { force: true });
    }
    // What an image took comes off both cursors before a page is translated: a bootstrap image has
    // no code of its own, and a whole one is the only translation its arena holds.
    this.cellTail += answer.meta.cells ?? 0;
    this.mapTail -= answer.meta.maps ?? 0;
    return answer;
  }

  stop() {
    this.child.stdin.end();
  }
}

/// One guest run: the module, the table its code lives in, and the dispatch table behind it.
export class Mach {
  constructor({ instance, memory, meta, kernel, translator, imports }) {
    // A dispatch word is packed by a convention the translator and this host both hold, and a module
    // from a build that held a different one misreads every entry it holds: a cached module from an
    // older build is stale, and saying so is better than running it.
    if (meta.block_bits !== BLOCK_BITS || meta.table_at === undefined || meta.abi !== ABI) {
      throw new Error(
        `the module was translated with ${meta.block_bits} block bits in a dispatch word, ` +
          `table address ${meta.table_at} and abi ${meta.abi}, this host reads ${BLOCK_BITS}, ` +
          `a table address and abi ${ABI}: it is from another build, and has to be translated ` +
          `again`,
      );
    }
    this.instance = instance;
    this.memory = memory;
    this.meta = meta;
    this.kernel = kernel;
    this.translator = translator;
    this.imports = imports;
    this.table = instance.exports.tbl;
    this.lineage = new Lineage(this.table.length);
    this.pageInstances = new Map();
    /// Which pages each installed page module holds, by key: what a write has to consult to know
    /// whether a module's code is stale, since a module's key names the pc that asked for it and not
    /// the code it carries.
    this.covers = new Map();
    /// Pages the guest has written to since they were translated: the file no longer says what
    /// they hold, so the next translation of one is taken from memory instead. Held as merged
    /// ranges, because the ranges a program names are its whole arenas: a munmap of a 4 GiB heap
    /// would otherwise put a million pages in a set.
    this.patched = [];
    /// The image pages that hold a block, from the translation: the dispatch words of those pages
    /// are the translator's, so forgetting one means clearing the slots it wrote.
    this.imagePages = meta.pages ?? [];
    this.view = new DataView(memory.buffer);
    /// Where the lookup reads the table's base and mask, what it finds there now, and how many of
    /// its slots hold an entry. A table that grows past three quarters full is doubled.
    this.tableAt = meta.table_at;
    /// How many times the dispatcher handed back a pc it had no word for, which is one page
    /// translation each: `KOINEVM_CENSUS` prints it, and it is the price of a table that only holds
    /// the pcs its code hands over.
    this.misses = 0;
    /// What a miss spent, in the order it spends it: the pipe to the translator and its work, the
    /// engine's compile of the module, the install, and the run that follows it. `KOINEVM_USAGE`
    /// prints the totals beside the guest's own time, which is the only way to see that a program
    /// can spend more of its wall clock translating than executing.
    this.phases = [0, 0, 0, 0, 0];
    this.links = new Map();
    /// The blocks a page named that have no slot yet, by pc: `[region slot, block]`. The dispatcher
    /// takes one when it asks for the pc, and until then the table holds no word for it. A slot
    /// costs a probe of the table at every dispatch of the run, and a region's blocks are mostly
    /// reached by a `br` inside it, so a program whose regions are big would pay for slots nothing
    /// dispatches to.
    this.held = new Map();
    this.reload(Number(meta.table_live ?? 0));
    this.rememberLinks(meta.links);
    this.refreshLinks(meta.links);
  }

  /// Take the table the guest's memory holds: the translation left one, a fork's child inherited its
  /// parent's with the copy, and this host has moved it since whenever it grew.
  reload(live) {
    this.base = this.view.getUint32(this.tableAt, true);
    this.mask = this.view.getUint32(this.tableAt + 4, true);
    this.slots = this.mask + 1;
    this.live = live;
  }

  /// The table a fork's child needs: the same slots holding regions that write to its own memory.
  adopt(lineage, parent) {
    // A fork's cells arrive with its copied memory. Their payloads still work because the child's
    // table is a copy with the same lineage slots, filled here with the child's own region functions.
    this.lineage = lineage;
    this.growTo(lineage.slots);
    this.held = new Map(parent.held);
    for (const [key, page] of parent.pageInstances) {
      this.instantiate(key, page.source, lineage.slotOf.get(key));
    }
    this.reload(parent.live);
  }

  instantiate(key, source, base) {
    // The page module imports the same memories the image got: the engine's state in the first and
    // a chunk of the guest's address space in each of the rest. It also imports the image's chunk
    // helpers, which is why it carries none of its own: an arm per chunk in each of twenty-three
    // functions is most of a page module's bytes at a big address space, and it is dead code in
    // every page whose code stays below the first memory.
    const env = { ...this.imports, mem: this.kernel.space.memories[0], tbl: this.table };
    // The guest's register file is the image's globals, and a page module names the same ones:
    // both instances have to see one set of registers for control to cross between them. v128
    // globals pass between instances but not through JS, which is why they are never read here.
    for (let i = 0; i < REG_INT; i++) env[`x${i}`] = this.instance.exports[`x${i}`];
    for (let i = 0; i < REG_VEC; i++) env[`v${i}`] = this.instance.exports[`v${i}`];
    this.kernel.space.memories.forEach((memory, k) => {
      if (k > 0) env[`g${k}`] = memory;
    });
    if (this.kernel.space.chunks > 1) {
      for (let i = 0; i < ACCESS_HELPERS; i++) {
        const helper = this.instance.exports[`chunk${i}`];
        if (!helper) throw new Error(`the image exports no chunk${i} helper for a page module`);
        env[`chunk${i}`] = helper;
      }
    }
    const inst = new WebAssembly.Instance(source.module, { env });
    for (let i = 0; i < source.regions.length; i++) {
      this.table.set(base + i, inst.exports[`r${i}`]);
    }
    this.pageInstances.set(key, { source, instance: inst });
    // The pages this module actually holds. A region runs past the page it was asked about, so a
    // module can carry code from the two pages above it, and a write there has to find this module
    // by what it holds rather than by the pc in its key.
    const pages = new Set();
    for (const region of source.regions) {
      for (const [, block] of region.slots) pages.add(block & ~0xfff);
    }
    this.covers.set(key, pages);
    this.rememberLinks(source.links);
    return inst;
  }

  /// Where a pc's entry is, or the empty slot it would take: open addressing with linear probing,
  /// the same probe the translator uses to build the table. The probe is bounded by the table, so a
  /// table with no room left reports itself instead of searching for an empty slot forever.
  ///
  /// A slot's tag is the whole key, and a key is `pc >> 2` for a pc that may be above 4 GiB: the
  /// arithmetic is a division and a modulo rather than a shift and a mask, because the bitwise
  /// operators of this host are 32-bit and would fold two pcs 4 GiB apart into one slot.
  probe(pc) {
    const key = Math.floor(pc / 4);
    const want = key + 1;
    let at = key % this.slots;
    for (let n = 0; n < this.slots; n++) {
      const addr = this.base + at * TABLE_SLOT;
      const tag = this.view.getBigUint64(addr + 8, true);
      if (tag === BigInt(want) || tag === 0n) return { addr, tag, want };
      at = (at + 1) % this.slots;
    }
    throw new Error(`no room in the dispatch table for 0x${pc.toString(16)}`);
  }

  /// Double the table: build what it holds into twice the slots, then say where it went. The copy is
  /// of live entries only, into memory no slot of the old table touches, and a rebuild from the
  /// entries also mends any probe chain a cleared slot had cut.
  ///
  /// A key's new home is its old home or that plus the old slot count, because the mask only gains a
  /// bit: the bit that decides is `log2(slots)` of `key + 1`, which the low word of the tag holds.
  grow() {
    const slots = this.slots * 2;
    const bytes = slots * TABLE_SLOT;
    const oldBegin = this.base;
    const oldEnd = oldBegin + this.slots * TABLE_SLOT;
    // Generations are taken from the bottom of the arena up, so a build never reads what it writes.
    let at = oldEnd;
    if (at + bytes > TABLE_ARENA_END) at = TABLE_BASE;
    if ((at + bytes > oldBegin && at < oldEnd) || at + bytes > TABLE_ARENA_END) {
      throw new Error(`the dispatch table cannot grow to ${slots} slots inside its arena`);
    }
    const view = this.view;
    new Uint8Array(this.memory.buffer, at, bytes).fill(0);
    const shift = 31 - Math.clz32(this.slots);
    const mask = slots - 1;
    // Slots are read and written a word at a time: half of them are empty, and a table at its
    // largest is a hundred million words.
    const empty = (o) => view.getUint32(o, true) === 0 && view.getUint32(o + 4, true) === 0;
    for (let i = 0; i < this.slots; i++) {
      const from = oldBegin + i * TABLE_SLOT;
      const lo = view.getUint32(from + 8, true);
      const hi = view.getUint32(from + 12, true);
      if (lo === 0 && hi === 0) continue;
      // Where the key hashes to, not where a probe left it: the low word of the tag is the key's low
      // word plus one, and the mask is under 2^32, so the borrow out of a zero word only matters to
      // bits no mask above 25 has.
      const key = lo === 0 ? 0xffff_ffff : lo - 1;
      const up = (key >>> shift) & 1;
      let j = (key & (this.slots - 1)) + (up ? this.slots : 0);
      while (!empty(at + j * TABLE_SLOT + 8)) j = (j + 1) & mask;
      const to = at + j * TABLE_SLOT;
      view.setUint32(to, view.getUint32(from, true), true);
      // The pad word travels with the entry: it says why the slot exists and whether it has been
      // dispatched to, which a rebuild would otherwise forget.
      view.setUint32(to + 4, view.getUint32(from + 4, true), true);
      view.setUint32(to + 8, lo, true);
      view.setUint32(to + 12, hi, true);
    }
    this.base = at;
    this.mask = mask;
    this.slots = slots;
    view.setUint32(this.tableAt, at, true);
    view.setUint32(this.tableAt + 4, mask, true);
    if (process.env.KOINEVM_TRACE_TABLE) {
      console.error(`dispatch table: grown to ${slots} slots at 0x${at.toString(16)}, ${this.live} held`);
    }
  }

  /// What the dispatch table says about a pc, for checking an insert against the answer.
  lookup(pc) {
    const { addr, tag, want } = this.probe(pc);
    return tag === BigInt(want) ? this.view.getUint32(addr, true) : 0;
  }

  rememberLinks(links = []) {
    for (const [cell, target] of links) {
      let cells = this.links.get(target);
      if (!cells) this.links.set(target, (cells = new Set()));
      cells.add(cell);
    }
  }

  forgetLinks(links = []) {
    for (const [cell, target] of links) {
      const cells = this.links.get(target);
      if (!cells) continue;
      cells.delete(cell);
      if (cells.size === 0) this.links.delete(target);
    }
  }

  patchLinks(pc, payload) {
    for (const cell of this.links.get(pc) ?? []) this.view.setUint32(cell, payload, true);
  }

  refreshLinks(links = []) {
    for (const [, target] of links) this.patchLinks(target, this.lookup(target));
  }

  dispatch(pc, slot, block, category) {
    // A translation fills the table to half when it is built, and three quarters is where the probes
    // it saves cost more than the copy that avoids them.
    if ((this.live + 1) * 4 > this.slots * 3) this.grow();
    const { addr, tag, want } = this.probe(pc);
    if (tag === BigInt(want)) {
      this.patchLinks(pc, this.view.getUint32(addr, true));
      return; // another page already claimed this address
    }
    const payload = (((slot + 1) << BLOCK_BITS) | block) >>> 0;
    this.view.setUint32(addr, payload, true);
    this.view.setUint8(addr + SLOT_CATEGORY, category ?? CAT_PAGE_OTHER);
    this.view.setBigUint64(addr + 8, BigInt(want), true);
    this.live += 1;
    this.patchLinks(pc, payload);
    if (process.env.KOINEVM_DISPATCH_PC && pc === Number(process.env.KOINEVM_DISPATCH_PC)) {
      console.error(`dispatch 0x${pc.toString(16)} -> slot 0x${slot.toString(16)} block ${block}`);
    }
  }

  /// Drop the translation of a block, so the next jump to it goes through the translator again.
  clearDispatch(pc) {
    const { addr, tag, want } = this.probe(pc);
    if (tag !== BigInt(want)) return;
    this.view.setUint32(addr, 0, true);
    this.view.setBigUint64(addr + 8, 0n, true);
    this.live -= 1;
  }

  /// What the table holds, by why each slot exists and whether the dispatcher ever named it. A run
  /// that was translated with `track_slots` leaves a mark in every slot it dispatched to, so this
  /// says which entries earned their bytes and which never did.
  census() {
    const rows = new Map();
    for (let i = 0; i < this.slots; i++) {
      const at = this.base + i * TABLE_SLOT;
      if (this.view.getUint32(at + 8, true) === 0 && this.view.getUint32(at + 12, true) === 0) continue;
      const cat = this.view.getUint8(at + SLOT_CATEGORY);
      const row = rows.get(cat) ?? { total: 0, used: 0 };
      row.total += 1;
      if (this.view.getUint8(at + SLOT_USED) !== 0) row.used += 1;
      rows.set(cat, row);
    }
    return rows;
  }

  /// Whether the guest has written to the page at `at` since it was translated.
  isPatched(at) {
    let lo = 0;
    let hi = this.patched.length - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const span = this.patched[mid];
      if (at < span.lo) hi = mid - 1;
      else if (at >= span.hi) lo = mid + 1;
      else return true;
    }
    return false;
  }

  /// Mark every page in `[lo, hi)` as holding what the guest put there rather than what the file
  /// did, as one merged range: the ranges a program names are its arenas.
  markPatched(lo, hi) {
    const out = [];
    let start = lo;
    let end = hi;
    let placed = false;
    for (const span of this.patched) {
      if (span.hi < lo) {
        out.push(span);
        continue;
      }
      if (span.lo > end) {
        if (!placed) {
          out.push({ lo: start, hi: end });
          placed = true;
        }
        out.push(span);
        continue;
      }
      start = Math.min(start, span.lo);
      end = Math.max(end, span.hi);
    }
    if (!placed) out.push({ lo: start, hi: end });
    this.patched = out;
  }

  /// Without a dispatch word of its own, the first four-byte pc at or after `at`.
  firstImagePage(at) {
    let lo = 0;
    let hi = this.imagePages.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.imagePages[mid] < at) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  /// Forget every page whose code lies in `[lo, hi)`: the guest changed what is there, so the
  /// module that was translated from it is a translation of bytes that no longer exist. The slots
  /// stay in use - a fork's parent may still be running them - and the next translation of the page
  /// takes a range of its own.
  forgetRange(lo, hi) {
    // A range can be a program's whole arena, four gigabytes of it, so the pages are marked as one
    // span and the words cleared are the ones a page is known to own: the image's, which the
    // translator listed, and the ones this host dispatched. Walking every four-byte slot the range
    // covers would be a billion probes to find the handful of blocks that were in it.
    this.markPatched(lo, hi);
    // No stale tail call may survive the dispatch entries it bypasses. An indirect call site keeps
    // the last target it found, and its payload names a table slot the host may hand to another
    // region, so every cell goes rather than the ones a translation listed: a site whose cell is
    // zeroed falls back to the probe, which is correct whatever the slot means now.
    const cellTop = this.translator.cellTail;
    if (cellTop > LINK_BASE) {
      new Uint8Array(this.memory.buffer, LINK_BASE, cellTop - LINK_BASE).fill(0);
    }
    const space = this.kernel.space;
    for (let p = Math.floor(lo / 0x1000); p < Math.ceil(hi / 0x1000); p++) {
      space.ptes[p] &= ~PTE.TRANSLATED;
    }
    for (let i = this.firstImagePage(lo); i < this.imagePages.length && this.imagePages[i] < hi; i++) {
      const page = this.imagePages[i];
      for (let pc = page; pc < page + 0x1000; pc += 4) this.clearDispatch(pc);
    }
    for (const key of [...this.lineage.slotOf.keys()]) {
      const at = key.lastIndexOf(":");
      const pc = Number(key.slice(at + 1));
      // The blocks decide, not the key: a module carries the regions of the page it was asked about
      // and the pages those regions run into, so a caller and the callee it was translated with are
      // one stale unit when either one's page is rewritten.
      let hit = pc >= lo && pc < hi;
      if (!hit) {
        for (const covered of this.covers.get(key) ?? []) {
          if (covered >= lo && covered < hi) {
            hit = true;
            break;
          }
        }
      }
      if (!hit) continue;
      const page = this.pageInstances.get(key);
      if (page) {
        for (const region of page.source.regions) {
          for (const [, block] of region.slots) {
            this.clearDispatch(block);
            this.held.delete(block);
          }
        }
        this.forgetLinks(page.source.links);
        this.pageInstances.delete(key);
      }
      this.covers.delete(key);
      this.lineage.slotOf.delete(key);
      pageModules.delete(key);
    }
  }

  hasDispatch(pc) {
    const { tag, want } = this.probe(pc);
    return tag === BigInt(want);
  }

  growTo(want) {
    if (want <= this.table.length) return;
    // Twice what is asked for: a table grows by one page's regions at a time as a program runs,
    // and every growth copies the whole table. Doubling turns 630 copies of a growing table into
    // a dozen, and the unused slots hold nothing that a dispatch word can name.
    const to = Math.max(want, this.table.length * 2, 64);
    this.table.grow(to - this.table.length);
  }

  async translateAndResume(pc) {
    // A block a page named is waiting for the slot the dispatcher would otherwise translate a page
    // for: a poll that stopped a run at a block in the middle of its region comes back here.
    const held = this.held.get(pc);
    if (held !== undefined) {
      this.held.delete(pc);
      this.dispatch(pc, held[0], held[1], CAT_PAGE_OTHER);
      return this.kernel.usage.run(() => this.instance.exports.run(0n, 0n, 1));
    }
    this.misses += 1;
    const T = [performance.now()];
    const image = this.kernel.space.imageOf(pc);
    const imageBase = image ? image.base : 0;
    const host = image ? image.host : "-";
    const where = (at) =>
      `${image ? host.split("/").pop() : "generated code"}+0x${(at - imageBase).toString(16)}`;

    const key = `${host}:${imageBase}:${pc}`;
    T.push(performance.now());
    // A page the guest wrote to is translated from what it holds now: the file says what the loader
    // put there, and a guest that patches its own code has moved past that. A page with no file
    // behind it is code the guest generated, so every translation of it comes from memory.
    const from = Math.floor(pc / 0x1000) * 0x1000;
    const patched = !image || this.isPatched(from);
    let page = patched ? null : pageModules.get(key);
    if (!page) {
      const bytes = patched
        ? Buffer.from(this.kernel.space.bytes(from, 0x1000)).toString("hex")
        : null;
      const answer = await this.translator.page(image ? image.host : null, imageBase, pc, bytes);
      if (!answer.ok) throw new Error(`translating 0x${pc.toString(16)}: ${answer.error}`);
      let module;
      try {
        module = new WebAssembly.Module(answer.wasm);
      } catch (e) {
        throw new Error(`the page at ${where(pc)} does not validate: ${e.message}`);
      }
      page = {
        module,
        regions: answer.regions,
        links: answer.links ?? [],
        unsupported: answer.unsupported,
      };
      if (!patched) pageModules.set(key, page);
      // A refusal costs an instruction, so a guest that meets one traps there and the run stops.
      // What the log is for is knowing which are met at all: `KOINEVM_LOG_GAPS=1` leaves the pages
      // out and prints the refusals alone.
      if (page.unsupported.length && process.env.KOINEVM_LOG_GAPS && !process.env.KOINEVM_TRACE_PAGES) {
        for (const [at, word, why] of page.unsupported) {
          console.error(`gap at ${where(at)} (${word}): ${why}`);
        }
      }
      if (process.env.KOINEVM_TRACE_PAGES) {
        console.error(
          `page ${where(pc)}: ${page.regions.length} regions, ${answer.wasm.length} bytes wasm` +
            (page.unsupported.length ? `, ${page.unsupported.length} gaps` : ""),
        );
        for (const [at, word, why] of page.unsupported) {
          console.error(`  gap at ${where(at)} (${word}): ${why}`);
        }
        if (process.env.KOINEVM_TRACE_REGIONS) {
          for (const region of page.regions) {
            const blocks = region.slots.map(([, b]) => b.toString(16)).join(" ");
            console.error(`  region 0x${region.entry.toString(16)}: ${blocks}`);
          }
        }
      }
    }

    T.push(performance.now());
    // The slot a page's regions take is a property of the lineage, not of this run: the fork's
    // memory holds dispatch words that name them.
    let base = this.lineage.slotOf.get(key);
    if (base === undefined) {
      base = this.lineage.slots;
      // A dispatch word holds the region slot above the block index, so a run that needs more slots
      // than those bits hold would corrupt every entry it writes.
      if (base + page.regions.length > SLOT_MAX) {
        throw new Error(
          `region slots exhausted: ${base} in use, ${page.regions.length} more for 0x${pc.toString(16)}`,
        );
      }
      this.lineage.slots += page.regions.length;
      this.lineage.slotOf.set(key, base);
    }
    if (!this.pageInstances.has(key)) {
      this.growTo(this.lineage.slots);
      this.instantiate(key, page, base);
    }
    // The page holds translated code now, so a `mprotect` that makes it writable is a guest about
    // to write new code there and the translation of what it held before has to go.
    this.kernel.space.markTranslated(from);

    for (let i = 0; i < page.regions.length; i++) {
      const region = page.regions[i];
      // The pc that asked for the page is the only entry here the image did not name, so it is the
      // one a census will want to tell apart from the page's own entry points.
      const entry = region.entry === pc ? CAT_PAGE_TARGET : CAT_PAGE_OTHER;
      for (const [b, at] of region.slots) {
        if (b === 0 || at === pc) this.dispatch(at, base + i, b, entry);
        else this.held.set(at, [base + i, b]);
      }
    }
    this.refreshLinks(page.links);
    T.push(performance.now());
    if (!this.hasDispatch(pc)) {
      throw new Error(`translated 0x${pc.toString(16)} but no block starts there`);
    }
    const out = this.kernel.usage.run(() => this.instance.exports.run(0n, 0n, 1));
    T.push(performance.now());
    for (let i = 1; i < T.length; i++) this.phases[i - 1] += T[i] - T[i - 1];
    if (process.env.KOINEVM_TRACE_PAGES)
      console.error(`  phases ${T.slice(1).map((t, i) => (t - T[i]).toFixed(1)).join(" ")} status ${out}`);
    return out;
  }
}
