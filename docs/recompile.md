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

### The bound an address does not have to be asked about

An access compares its 64-bit address with the memory's size, which is what makes a wild pointer a
fault rather than a read of whatever the wrapped address names. Two sources of address are already
known to be inside:

* the stack pointer, because the entry guard compares it with the space less the furthest an access
  can reach above it (`STACK_SLACK`), so everything a region does to its own frame is inside the
  space by that arithmetic;
* a page the image's own `adrp` or `adr` names, because the address is one this translation resolved
  out of the guest's code, and an image lives below the space's end.

### A pair is one page-table question

The two halves of an `ldp` or an `stp` are sixteen adjacent bytes, so the page table is asked once
for the pair rather than once for each half.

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

Later in the same session: the poll's budget write-back costs a leaf region two operations at every
exit and is now skipped where the region cannot spend it, and the one-memory address space of the
section below deleted the chunk test. `blr` fell from 292 to about 215 ms and `mem` from 239 to 186
over the whole session.

The address type is the one regression: measured alternately against the tree before it, minutes
apart and three runs each, `mem` goes from 178 to 186 ms, and the `loop`, `call`, `dsp` and `flags`
kernels do not move outside the 15% this machine swings by itself.

Real programs, `tools/run-rootfs.sh`, with the translation cache dropped on both sides so the
translator is measured too. The column is the whole session, which is what a program's wall clock
pays:

| | before | after |
|---|---:|---:|
| `python3 -c pass`, session | 1.33 s | 1.18 s |
| `git --version`, session | 246 ms | 240 ms |

And the workload the rest of this section is measured on, `/tmp/work.py`, in the same alternating
way, three runs of each: 2234 ms of guest time before the one-memory work, 1713 ms after all of it,
so 23%. A three-million iteration `while` loop went from 2135 to 1726 ms over the same span.

The shape of it: the kernels a pass can see through moved 20% to 40%, and CPython moved 18% once
the checks above landed. CPython is still about 18x native on this workload, and what is left is
one third address checks and two thirds the guest's own translated code at two to three cycles an
instruction where native runs it at a fraction of one.

## What an access costs

Ablation, not guesswork, on the same workload: each row removes one thing and measures what the
guest's own CPU time becomes.

| `/tmp/work.py`, guest time | |
|---|---:|
| as it stands | 1670 ms |
| with the bound gone (unsound, measured only) | 1697 ms, so 6% |
| with the page table's byte never read (unsound, measured only) | see below |
| with the preemption poll gone (unsound, measured only) | 1782 ms, so 1% |

The page table's byte was the biggest single thing an access did, one `load8` plus an `and` and a
test, on every access, in a program that is otherwise a pointer chase. Measured on the tree before
the run hoist: removing the load and its address arithmetic was 350 ms of 1733, and removing the
test and the branch as well was another 325, so the whole check was 29% of the run. What cut it
down:

* **The chunk test is gone.** It asked which of the address space's 4 GiB memories an address was
  in, and one memory addressed by the guest's own 64-bit address has no such question. That was 27%
  of the run.
* **The frame proof covers what a region does to its own frame.** The region's entry proves the
  stack pointer's page and the one below it - the window the two table bytes the guard reads really
  hold - and every access inside it then skips the table. It used to require a region with no call,
  syscall or computed jump in it, which excludes every region a real program is hot in; it can be
  granted to any region, because the guard runs on every entry the dispatcher makes, including its
  return to a block in the middle.
* **A block asks once for a group of accesses.** Accesses through one base register, with one
  permission between them, whose addresses all lie inside two pages, are one question: the pages
  the group can reach are the pages its accesses can land in, because an address between the two is
  in one of them. A group of loads is checked before its first access and its accesses then cost
  nothing at all - a load that did not happen leaves nothing behind. A group of stores keeps its
  answer in a local and each of its accesses tests that instead, because a store that ran before the
  fault would have changed what the guest sees. The one comparison against the address space goes
  with it. That is the `mem` kernel from 183.7 to 101.8 ms, and a real program from 1786 to 1670,
  where the groups cover 32% of the accesses and the frame proof another 30%; what is left of the
  page table is 5.5% of the run.
* **A permission is one bit.** The table's byte already says which of read and write a page allows,
  and each implies the page is mapped, so the test is `b & bit` and a branch rather than an `and`, a
  compare and a mask. What it does *not* want is to be a function: a call to a per-shape check
  helper is 39% slower (2472 against 1777), because a call and its two arguments cost more than the
  twenty operations it replaces.
* **The preemption poll** is 1% of this workload: a backward branch opens with a budget decrement
  and a branch, and the budget is a local because a global would be a memory round trip per
  iteration. Cutting it needs the dispatcher to check the budget, so that a loop which leaves the
  region at a call does not also need a poll, and that trades a check per dispatch for a check per
  iteration.

## Where a real program's time goes

`KOINEVM_USAGE=1` splits the session into the guest's own translated code, this kernel's work inside
a syscall, and everything else, which is a page being translated and a module compiled. The
workload is `tests`-shaped rather than a numeric loop: it counts words in 60k generated words
through a class with methods, throws and catches, sorts, formats, serialises with `json`, runs a
300k-iteration generator expression and 17k calls of a recursive `fib`.

| `/tmp/work.py` | native | guest |
|---|---:|---:|
| CPU in the program | 102 ms | 1730 ms, 17x |
| session wall clock | 119 ms | 2410 ms |
| of which translating 630 pages | - | 680 ms, 28% |

That is the shape of what is left: the guest's own code is 17x native and it is two thirds of the
wall clock, so the emitter is still the first target; but a program that reaches much of its own
code pays a quarter of its wall clock for code that did not exist when it started, and a native run
never pays that at all.

## One memory, addressed by the guest's own address

The address space used to be a sequence of 4 GiB wasm32 memories, because that is the most one
wasm32 memory holds: every access asked which one it was in, and the ones above the first went
through a helper, wrapped their 32-bit offset, and copied a straddling access through scratch. That
chunk test was 27% of a real workload and 22% of the `mem` kernel.

It is one memory now, declared `memory64`, and the guest's 64-bit address is its linear-memory
offset. The emitter's chunk machinery went with it: no test, no wrap, no helper per access shape,
no straddle copy. The space is 16 GiB, which is what this engine's memory64 may be - V8 answers a
module that asks for 262144 pages with the memory and one that asks for 128 GiB with a refusal - so
the layout puts the page table and the stack at the top of the 16 GiB it has.

What it costs: a 4 GiB wasm32 memory uses the engine's guard region and needs no bounds check of
its own, and an `i64`-addressed memory is 2% to 4% slower per access in a microbenchmark. The `mem`
kernel gives up about 5% for it. A real program gains 18%, and that is the checks above rather than
the address type.

Safari does not ship memory64, so this tree runs on Node. That is the one switch `docs/prior-art.md`
asks for, and it is not here: a wasm32 path would be a second emitter for every access.

## What is next, in the order the numbers put it

1. **The page table's byte, hoisted.** It is 33% of the run and every access pays it. Two ways in:
   hoist it out of a loop whose base register and offsets are known to stay inside one page, which
   is a value-range question over the loop's induction variables; or keep the last page the region
   asked about in a local, which is sound because the table cannot change while a region runs (its
   only way out is a tail call). Tried and rejected: one branchless test for the bound and the
   permission together, which is 2218 ms against 1992 - the arithmetic costs more than the branch
   it saves. Landed: the run hoist under "what an access costs", which asked the table once per
   group of accesses instead. Also tried and rejected, all measured by alternating whole runs, since
   this machine moves a number by 10% on its own:
   the dispatch cache read out of the dispatcher, on the theory that a computed goto thrashes one
   entry (dsp 143.4 against 145.1, call 86.5 against 87.3, but a real program 1675 against 1655:
   returns are what a one-entry cache is for);
   the table's base as the `memarg` offset of the load, so no add names it (1824 against 1733: an
   `i64` offset above 4 GiB stops folding into the addressing mode and becomes a constant to
   materialise); the address kept on the wasm stack instead of a local per access (1669 against
   1675: TurboFan already handles the local); and a statically known address, from the `adrp` the
   block resolved, written as a constant instead of a register and an add (1665 against 1675, and
   the kernels did not move: a constant above 4 GiB is two instructions, which is what the register
   read and the add cost).
2. **A dispatch slot for the pc a `br` names, without the probe.** Measured first, and it is not
   there to win: a python run leaves wasm 35.8 million times (a counter in the dispatcher, at
   `KOINEVM_COUNT_DISPATCH`) and the dispatcher is 6.7% of it, which is 3.1 ns a dispatch, and the
   table is built two slots for every one in use, so the *first* step of the probe answers almost
   every time: the open-addressed walk is already a direct-mapped cache. What an interpreter pays
   is the indirect branch itself, one per bytecode, which a native run pays too. The rest of this
   entry is why a slot per pc would not help either: A computed goto is what an
   interpreter's bytecode dispatch compiles to, and CPython builds its target table at run time, so
   the translator cannot read it and `emit_dispatch` has no map to consult. Every bytecode is then
   an open-addressed probe: `dsp` costs 5.9 ns a step against 0.5 native, and a twin of that kernel
   with the branch taken out costs 3.4, so one computed goto is 2 ns of it. The map already exists
   as a per-region structure in guest memory, and the host already knows a pc is a `br` target when
   it is asked to translate for it: the fix is to allocate an empty map per region that has a `br`
   and let the host fill it, so the site's existing lookup answers the second time. Tried: the same
   probe a `blr` carries, emitted at every `br` site whose region map misses. It is 3% off `dsp`
   and 2% *on* a real program, because an interpreter has one such site per bytecode handler and
   the region that holds them is already the biggest function the engine compiles: more code there
   costs more than the dispatcher round trip it saves. And "discovery across pages" is what discovery
   already does: `Site::insns` is the whole image, so a region absorbs a jump table's targets
   wherever they sit, and one python region holds blocks of three pages. Raising the absorption
   budget past the 512-block cap moves nothing, and raising the cap ends the run: TurboFan runs its
   own zone out of memory compiling the ~400 KB function one region of that size becomes.
3. **A call and a return without the dispatcher.** Tried and reverted: a non-tail `call_indirect`
   with the callee's `return` checked against the call site's own address, guarded by a depth
   counter so guest recursion cannot outgrow the engine's stack. It cost more than it saved, because
   the guard is a global read, an increment, a compare and a branch on both sides of the call, and a
   tail call does not keep a frame the engine has to build. `blr` went from 252.6 to 276.8 ms. What
   would work is the same trick without the guard: keeping the frame only for a callee whose region
   holds no call, where the depth is one by construction.
4. **Translation, page by page.** 630 translations for one script, every one of them synchronous
   inside the session loop and about 1.2 ms each. Three ways in, in increasing order of work: batch
   the misses (one pipe round trip per group of pages), move the translator into the host's process
   so a miss is a function call, and cache translations on disk so a second run of the same program
   translates nothing.
5. **Keep a value on the wasm stack instead of a local.** `and x11, x9, #3` followed by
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
* `KOINEVM_BYTES=1` still prints where a region's bytes went, `KOINEVM_EXITS=1` where its exits are,
  and `KOINEVM_USAGE=1` says how much of a run's wall clock was the guest and how much was code that
  had to be translated before the guest could run it.
* Every region carries a name section entry with the address of its first block, and the dispatcher
  carries its own name, so `node --prof` and `node --print-wasm-code` say which guest code a run
  spent its time in instead of printing an index into a module: a python run is 18% in one region
  (`_PyEval_EvalFrameDefault`), 7% in the dispatcher, 3% in libc, and the rest spread over hundreds
  of regions.
* A profile of the guest's own code is the only way to see what an access costs in machine
  instructions, because the answer is the engine's: `--print-wasm-code` on a `mem` kernel shows
  `cmp`/`b.hs` in front of every load. That is `memory64`'s bounds check, one per wasm access, and
  no flag of this tree can remove it.
