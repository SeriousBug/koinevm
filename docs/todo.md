# TODO

Working notes, newest first. Each entry says what, why, and what would show it worked.

## The page table's byte is what a real program pays for

**State.** The flag word, the chunk test (gone with the one-memory address space), the frame proof,
the bound an address is proved not to need, and the indirect call site are done;
`docs/recompile.md` has what each one moved. `/tmp/work.py` went from 2234 ms of guest time to
1837, and what is left is a third address checks and two thirds the guest's own code.

**What is left, measured.** The page table's byte is 33% of that workload and the bound is 6%. The
byte is one `load8` and a test per access; hoisting it out of a loop, or keeping the last page a
region asked about in a local, is the next thing to try. Beyond that the guest's own code runs at
two to three cycles an instruction, which is a question of the emitter's code quality rather than
of any one check.

**What.** A `bl` to a known target is a direct wasm `call`, and the callee's `ret` is the `return`
that follows it. The caller compares the pc it got back against its own return address and continues
inline when it matches, handing the pc to the dispatcher when it does not.

**Why.** A CPython bytecode crosses the dispatcher several times, and every crossing is a hash
probe: `python3 -c pass` runs a second of guest code to print nothing, at about 20 ns a guest
instruction where a tight loop is 0.27 ns one. The static-call cell already made the *call* half
cheap (8.05 ns on the 50M loop); what is left is that a return is a dispatch too.

**How.** The blocker is the function id: `emit_regions` assigns one after a region's body is
emitted, so a caller cannot name a callee it has not emitted yet. Add the functions first, pass the
map in, and emit the bodies into them. Then at a `bl` site whose target is a region of this module:
`call $callee(<block>)`, compare the returned pc with `addr + 4`, and return it when it is
something else. A page module cannot name the image's regions and the image cannot name a page's, so
a cross-module call stays on the table, but a `call_indirect` that is not a tail call plus the same
comparison is still one probe instead of a probe in the dispatcher.

**Risks.** A wasm call frame per guest call bounds guest recursion by the engine's stack, which is
what the tail call avoided: either keep a depth counter and fall back to the dispatcher past a
limit, or only do this for a callee whose region holds no call at all, where the depth is one.

**What it should show.** `python3 -c pass`, node's own startup, and a call-heavy Python loop.

## Link static edges, and stop hashing on every transfer

**State.** Landed. A static call went from 23.78 to 8.05 ns/op on the 50M-call loop; the indirect
case (24.80) and CPython are unchanged, because both are `blr`. Two things had to be fixed first, and
neither was caused by linking:

- a page module is dropped by the pages it holds, not by the pc in its cache key (`7eaedba`), because
  a region runs past the page it was asked about;
- `mprotect` no longer clears `PTE.TRANSLATED` when it withholds write. A page that went back to
  read-only and was then made writable had no translation to forget, so it ran the bytes it had
  replaced. That is the same-page self-modifying case, now a scenario in `tests/guest/smc.c`.

The one-entry dispatch cache tried on top of this still traps with `table index is out of bounds` on
the `blr` workload: it must be reading a payload no live slot owns. That is the next thing to fix,
and the only work left before the indirect path can move at all.

**What.** A `bl` whose target is known at translation time should reach it without the dispatcher:
one cell per call site, holding where the target is, filled in when that target is installed and
cleared when it is invalidated. Emit the call as `return_call_indirect`, so the transfer costs no
wasm stack and the dispatcher is not entered.

**Why.** A guest call costs 23.10 ns against 0.88 native, and a call through a function pointer
24.04 against 0.71. Both are the same path: `emit_term` turns `bl` into a returned pc exactly as it
does `blr`, so a call and its `ret` are two dispatcher transfers at about 11.5 ns each. Measured with
a 50M-iteration loop compiled by the guest's own gcc and by clang for the oracle. Inside a region a
branch is 1.73 ns against 0.45, which is why the 500M-iteration integer kernel is 1.66x native while
CPython, which crosses the dispatcher several times per bytecode, is 18-20x. A Python-level call adds
302 ns, about thirteen guest calls.

A transfer costs, in the order the code pays it: the open-addressed probe (table base and mask loads,
a 64-bit hash, a 16-byte slot's tag load, compare, loop), a store of the pc into `SHADOW_PC`, the
`call_indirect`, and the callee prologue (a page-table load and compare for the stack pointer, and a
reload of FPCR from the shadow).

**Why now.** `docs/dispatch.md`'s line that a `return_call_indirect` "would not have helped" was
written when the register file was the region's parameter list, because a tail call pushes its
arguments in the caller. The file is in globals, so a tail call carries one i32.

**How.** A cell is a u32 in guest memory holding the target's dispatch payload:
`((region + 1) << BLOCK_BITS) | block`, which is what the host already computes in `dispatch()`. Zero
means unlinked and takes today's path.

At a `bl` site with static target:

    ;; cell base + 4 * site is a u32 the host maintains
    load cell
    if (cell != 0)
        block index := cell & BLOCK_MASK
        table index := (cell >> BLOCK_BITS) - 1
        return_call_indirect ty_region (table 0)
    ;; unlinked: what the site does today
    x30 := addr + 4
    return t

The cell holds a payload and not a function reference, so patching is a 32-bit store and needs no
table bookkeeping; the table index is the same number the host writes into dispatch slots, so it is
correct even when the host grows and moves the table.

- `src/wasm.rs` needs `return_call_indirect` (0x13) and the table form its immediate takes.
- `src/emit.rs`: an arena of cells, one per static `bl` site, base passed in with the translation so
  a page module's cells never collide with the image's or another page's; the cell address is a
  constant in the emitted code. The metadata reports, per site, the cell address and the target pc.
- `src/main.rs`: pass the cell base in `page` and `image` requests and carry the site list in the
  reply, alongside the regions it already lists.
- `host/pages.mjs`: allocate cell ranges per module, and patch a cell in `dispatch()` when the pc it
  names is installed, reading the payload that `dispatch()` computes. `forgetRange` zeroes every cell
  whose target falls in the range before clearing dispatch entries. Cells are per process, so a fork
  inherits them with the memory and they name the child's own table slots.
- `ret`, `blr` and `br` stay on the hash in this step.

**What it should show.** The 50M-call loop in `/tmp/xfer.c`, compiled in the guest by its own gcc,
goes from 23.10 ns per call to whatever one indirect call plus a prologue costs, with the `ret` half
of the pair still on the dispatcher. Then the CPython loop, `git status` and the integer kernel, to
confirm nothing else regressed.

**Risks.** A cell pointing at an invalidated target is a wrong answer, so cells are cleared before
the dispatch entries they name, on both the `mprotect`/`munmap` path and the store path. A poll on a
backward branch must survive a tail call, or a hot loop stops being preemptible. `return_call_indirect`
needs the wasm tail-call feature, which current Node, WebKit and Chrome all have; a page that cannot
be linked falls back to the return-pc path, so nothing depends on it for correctness.


## Also from the CheerpX study, smaller

- **A page translated once, not once per entry.** `translate_page` takes the reached pc as a region
  start and a region stop, so the module is a function of the pc and the cache key `host:base:pc` is
  not wrong so much as entry-sensitive. The python run makes 289 requests for 121 distinct pages:
  168 re-emissions, 7.4 MB of 12.7 MB, ~124 ms of 213 ms. The way out is entry-independent
  translation, which means a block start at every instruction of a page, or accumulating the entries
  a page has been asked for and re-emitting once with all of them.
- **`forgetRange` matches cached modules by their entry pc**, so a page whose entry sits outside an
  invalidated range but which overlaps it keeps its module. Fixing the key fixes this too.
- **Nothing survives a run.** Page modules are in memory only, so every launch re-translates. The
  studied runtime does not regenerate its batches across a guest process exiting.
- **The address space is one memory now.** 16 GiB, `memory64`, no per-memory instantiation cost and
  no chunk test. What it costs is that Safari does not ship memory64, so the tree runs on Node only.
- **Batch the misses.** One page per translator round-trip, over a pipe, at 0.7-2.0 ms per request,
  synchronously inside the session loop.
