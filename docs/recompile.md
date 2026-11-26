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
| `flags` `subs`/`b.ne` | 45.0 | 25.4 ms | -44% |
| `loop` a counted integer loop | 50.9 | 34.2 ms | -33% |
| `mem` 4 loads + 4 stores an iteration | 236.9 | 185.6 ms | -22% |
| `call` a direct call and its ret | 95.6 | 84.3 ms | -12% |
| `blr` a call through a function pointer | 291.2 | 250.6 ms | -14% |
| `dsp` a computed goto per step | 138.1 | 141.0 ms | flat |
| `dsp2` two computed gotos per step | 199.8 | 140.7 ms | -30% |

Real programs, guest time, `tools/run-rootfs.sh`:

| | before | after |
|---|---:|---:|
| `python3 -c pass` | 1148 ms | 991 ms |
| `python3 -c pass`, wall time | 1.34 s | 1.19 s |
| `git --version` | 247 ms | 239 ms |

The two numbers that matter for the shape of the work: an integer kernel is now 33% faster and a
CPython startup is 14% faster. CPython is still 40x native, and that is not the flags and not the
memory: it is the dispatcher. `python3 -c pass` runs 1.0 s of guest code to print nothing, which is
about 50M guest instructions at 20 ns each, and a tight loop here is 0.27 ns an instruction. A
CPython bytecode crosses the dispatcher several times, and every crossing is a hash probe.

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

## How to keep it honest

* `tools/golden.mjs` records a digest per fixture and can validate every page module the translator
  emits. A rewrite that should not change the output is proved not to, and a module that does not
  validate is named with its pc.
* `tools/kernels.sh N` rebuilds the kernel ladder from this tree and keeps the fastest of three
  runs, because this machine moves every number by 10% between runs on its own.
* `KOINEVM_BYTES=1` still prints where a region's bytes went, `KOINEVM_EXITS=1` where its exits are.
