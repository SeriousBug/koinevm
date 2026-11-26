# Recompilation: what the emitter knows before it writes an instruction

The translator used to be a template: one guest instruction in, one fixed sequence of wasm out. That
is the right way to get an ISA running and the wrong way to make it fast, because every decision
that removes work is a decision about more than one instruction. This is the layer that looks at a
region as a whole, and the passes that live on it.

Nothing here changes what the translator accepts. `docs/gaps.md` is still the measure of that.

## What a translation costs, and what it does not

Two costs, and they want different fixes:

| cost | where it shows | fix |
|---|---|---|
| the wasm a guest instruction becomes | 1.66x native on an integer kernel, 18-20x on CPython (`docs/poc-results.md`) | the passes below |
| translating a page at run time | 0.8 ms a page, 461 pages for `python3 -c pass`, ~11% of the run's wall time | one page translated once, not once per entry |

## The layer

`src/ir.rs` answers the questions the emitter asks before it writes one instruction. It emits no
wasm; it reads the blocks the discovery walk already built.

* **Which instructions read and write the condition flags.** With that, the liveness of the flag
  register through a region's block graph, to a fixpoint. A block reads what it was handed when it
  reads before it writes; a call, a return and a syscall are taken as clobbering the flags, which is
  what AAPCS64 says of every public interface.
* **What each instruction leaves behind.** Walking a block backwards from what the block hands on:
  a write nothing reads again before the next write is work the emitter skips.
* **Where control leaves a block**, which the fixpoint above needs and which the address proofs
  will use.
* **A frame slot the entry guard already proved**, which is the shape a stack-check proof takes.

## The passes that landed

### Flag liveness

`adds`, `subs`, `cmp`, `tst` and their families wrote the packed NZCV word whether or not anything
read it. The write is about twenty-five wasm operations and the read is six. A write that nothing
reads again before the next write, or before the block hands control somewhere that may write it,
is not emitted at all.

### A comparison feeding its branch

The commonest shape in compiled code is `cmp` and the branch in the next instruction. The branch is
answered from the comparison's own operands: `cmp x0, #1; b.ne` is `T0 == 0` and nothing else, and
the flag word is never written. For the "is the result zero" conditions, which is what a loop
counter and every `b.eq`/`b.ne` asks, the result the register file keeps is the value the branch
tests, so no temporary is needed either: the instruction stores it and the branch reads it back, or
`cmp`, which has no destination, tests it in place.

The flags are still written when a path after the branch reads them, which is what
`docs/dispatch.md` means by "the flags live across a block".

### An indirect call remembers where it went

A `blr` probed the dispatch table on every call: hash the pc, take the table's base and mask out of
a word, walk the open-addressed probe until the tag matched, read the payload. A function pointer
names one function for the whole run in almost every program, so the site keeps its last answer in
four cells of the arena and compares against it first. A miss costs one compare and falls into the
probe, which fills the cell. The host clears the whole cell arena when it invalidates a translation,
because a payload names a table slot it may hand to another region.

### The range check a chunk test already answered

An access below the first chunk compared its 64-bit address against the memory's size, and the only
thing that comparison can catch there is the address wrapping through the 32-bit offset it becomes.
A machine with more than one chunk has more than 4 GiB by definition and the chunk test that chose
this path already proved the address is below 4 GiB, so the comparison can never be true. Below one
chunk it stays.

### One page, one translation per entry

A page was translated once per entry pc, emitting every region the page holds each time: python
startup made 461 requests, and a second entry into a page re-emitted code that was already running.
The host now names the pcs a page was already translated for, and the translator stops there and
emits only what this entry reaches.

## What it moved

Same machine, same day, `tools/kernels.sh 25000000` (fastest of three runs) and a baseline built
from the commit before this work in a worktree, so both are measured by the same script:

| kernel | before | after | |
|---|---:|---:|---|
| `flags` `subs`/`b.ne` | 46.3 | 27.7 ms | -40% |
| `loop` a counted integer loop | 51.1 | 40.3 ms | -21% |
| `mem` 4 loads + 4 stores an iteration | 239.4 | 184.4 ms | -23% |
| `call` a direct call and its ret | 95.9 | 84.4 ms | -12% |
| `blr` a call through a function pointer | 292.3 | 252.6 ms | -14% |
| `dsp` a computed goto per step | 147.5 | 134.6 ms | -9% |
| `dsp2` two computed gotos per step | 210.2 | 138.7 ms | -34% |

Real programs, `tools/run-rootfs.sh`, with the translation cache dropped on both sides so the
translator is measured too:

| | before | after |
|---|---:|---:|
| `python3 -c pass`, guest time | 1105 ms | 1007 ms |
| `python3 -c pass`, wall time | 1.33 s | 1.18 s |
| `git --version`, guest time | 246 ms | 240 ms |

The shape of it: the kernels a pass can see through moved 20% to 40%, and a CPython startup moved
9%. CPython is still 40x native, and that is neither the flags nor the memory: it is the
dispatcher. `python3 -c pass` runs a second of guest code to print nothing, at about 20 ns a guest
instruction where a tight loop here is 0.27 ns one. A CPython bytecode crosses the dispatcher
several times, and every crossing is a hash probe.

## What is next, in the order the numbers put it

1. **A call and a return without the dispatcher.** A guest `bl` to a known target is a direct wasm
   `call`, and the callee's `ret` is the wasm `return` that follows it: the caller then compares the
   pc it got back against its own return address and continues inline when it matches. That is what
   makes CPython and node fast, and it is the one item on this list that needs a depth guard for
   guest recursion that would otherwise run out of wasm stack.
2. **A stack slot the entry guard already proved.** The region entry checks the page holding the
   stack pointer. Everything a function does through `sp` inside that page is then checked again per
   access, and it is the majority of the accesses in prologue-and-locals code. `ir::StackProof` is
   the shape of the answer: prove the frame's page once at entry, and prove a paragraph of code that
   cannot unmap it.
3. **A page-level check hoisted out of a loop.** `mem` is 8x native and every access pays the page
   table. A loop whose base register and offsets are known to stay inside one page needs the check
   once, not per iteration, and that is a value-range question over the loop's induction variables.
4. **Keep a value on the wasm stack instead of a local.** `and x11, x9, #3` followed by
   `add x8, x8, x11` moves the intermediate through a local that nothing else reads. Fusing the two
   is a peephole over consecutive instructions.

### The rest of the list, and why it is not in front

* **Width facts.** Every W-form instruction masks to 32 bits and widens back, which is 2.4% of a
  module's bytes but also two operations per value named. A "known zero-extended above bit 32" fact
  on a value removes most of it and lets W-form arithmetic stay in `i32` end to end. Worth doing
  behind the register file rather than instead of it, because the two share the same value tracking.
* **Structure the control flow for the whole function.** A stackifier over a real CFG turns forward
  edges into `block`s and back edges into `loop`s, which removes the per-region `br_table` and the
  24% of a module that is branch and call machinery today. It is a rewrite of region discovery, so
  it wants to come after the transfer path above, which changes what a region is for.
* **Poll less.** Every backward branch opens with a six-operation budget check. A loop that leaves
  the region already has a safe point at the call, but the dispatcher does not check the budget, so
  skipping the poll there would be unsound until it does.
* **Translate in the host's process.** A page miss is a pipe round trip to a child process, 0.7 to
  2.0 ms, and python makes 461 of them. Compiling the translator to wasm and instantiating it beside
  the guest removes the pipe and the process; `tools/replay-page.mjs` is the measurement of it.
* **A cache that survives a run.** Page modules are in memory only, so every launch translates
  again.
* **Batch the misses.** One page per round trip, synchronously inside the session loop.
* **Tiering.** Translate plainly at first and re-translate a function that gets hot with the passes
  on. The dispatch slots and the link cells already exist to publish a second translation, which is
  what makes this the cheap way to pay for expensive passes without paying for them at startup.

## How to keep it honest

* `tools/golden.mjs` records a digest per fixture and can validate every page module the translator
  emits. A rewrite that should not change the output is proved not to, and a module that does not
  validate is named with its pc.
* `tools/kernels.sh N` rebuilds the kernel ladder from this tree and keeps the fastest of three
  runs, because this machine moves every number by 10% between runs on its own.
* `KOINEVM_BYTES=1` still prints where a region's bytes went, `KOINEVM_EXITS=1` where its exits are.
