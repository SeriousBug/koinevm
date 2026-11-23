# TODO

Working notes, newest first. Each entry says what, why, and what would show it worked.

## Link static edges, and stop hashing on every transfer

**State.** Implemented once, measured, and reverted (commit `118cb80`, reverted in `d49f525`). It
worked: a static call went from 23.10 to 8.44 ns/op on the 50M-call loop, with the indirect case and
CPython unchanged because both are `blr`. Two things stopped it.

The acceptance case is now written and failing: `tests/smc.c` grew a same-page scenario, where the
caller and the patched callee are translated into the same module. With linking in, that scenario
returns the old code after the page is rewritten. The separate-page scenario passes, because
dropping the caller's module hides the hole; when caller and callee share a module, a linked cell
survives the write, or a dispatch entry does, and the old bytes keep running. Recording, per module, the pages it holds and dropping every module that covers the range was
tried; it is in the tree and the same-page case still fails, so a module's coverage is not the
only way a stale entry survives. The next place to look is a second translation of the same page
under a different entry, whose dispatch entries are not the ones being cleared.

The second thing is that a one-entry payload cache in the dispatcher, tried on top, traps with
`table index is out of bounds` on the `blr` workload, so the cache as built reads a payload that
belongs to no live slot. It was not kept.

So the order is: make invalidation complete first — every cell and every dispatch entry that any
live module owns, by block and not by key — and only then re-land the link cells. That is the
"record what a module covers" item below, and it is now the blocker rather than an optimisation.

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
- **The default address space costs every process.** 128 GiB is 32 wasm memories at about 1.7 ms
  each to instantiate: a 49-instruction static guest costs 62 ms at 4 GiB and 110 ms at 128 GiB.
  Consider a smaller default with `--mem-limit` for the programs that need the headroom.
- **Batch the misses.** One page per translator round-trip, over a pipe, at 0.7-2.0 ms per request,
  synchronously inside the session loop.
