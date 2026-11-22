# TODO

Working notes, newest first. Each entry says what, why, and what would show it worked.

## Link static edges, and stop hashing on every transfer

**What.** A `bl` whose target is known at translation time, and a direct branch leaving a region,
should reach their target without the dispatcher: a cell per exit, pointed straight at the target's
entry once that target is installed, and back at a fallback stub carrying the exit's pc when it is
invalidated. Emit those exits as `return_call_indirect`, so the transfer costs no wasm stack.

**Why.** Every transfer today is: an i64 pc returned, an open-addressed probe over 16-byte slots in
guest memory, a store of the pc into `SHADOW_PC`, a `call_indirect`, then the callee's prologue,
which re-checks the stack page and reloads FPCR from the shadow. python3's image has 158,725 exit
sites, of which 63,489 are calls. Measured on this machine: the 500M-iteration integer kernel runs at
1.66x native while a CPython loop costs 168 ns per iteration against 3.3 ns native, about 50x. The
difference between those two workloads is transfers, not arithmetic, and 50x is what a transfer
costing what ten to thirty guest instructions cost looks like. `docs/dispatch.md` measured the old
parameter-list ABI at 22.6 ns per call against 1.3 ns for the same call carrying nothing, which is
the same effect from the other side.

**Why now, and not before.** `docs/dispatch.md` says a `return_call_indirect` to the next region
"would not have helped", because a tail call pushes its arguments in the caller and the register file
used to be those arguments. The register file has been globals since, so a tail call carries one i32
block index. That paragraph is corrected now; the reasoning expired.

**How.**

- `src/wasm.rs` has no return-call opcodes. Add `return_call_indirect` and the table form it needs.
- Allocate a link cell per static exit: the target's table index, or the fallback's. Initialise to a
  fallback stub with the same signature carrying the exit's pc, so an unlinked call still resumes.
- Extend the translation metadata so the host knows caller-to-target edges, and patch every cell that
  names a target when that target is installed. Reset them to the fallback before the target's
  dispatch entries are cleared, on both the `mprotect`/`munmap` path and the store path.
- Keep `br`, `blr` and `ret` on the hash: they carry a value, and the whole 64-bit pc is the key.
- Keep a no-tail-call encoding, the way the studied runtime keeps a whole second core. Node and
  WebKit both have the feature; an engine that does not must still run.

**Measure first.** We have exit sites counted statically and no count of dispatches taken. A u32
counter bumped in the dispatcher, one per exit kind, printed at exit, turns the 50x inference into
arithmetic and says which of the four kinds to link first. Then a fixture of 10M calls to a tiny
function, before and after, reporting ns per call.

**Risks.** A cell pointing at a target that has been invalidated is a wrong answer, so the ordering
of unlink and clear is the correctness surface, and self-modifying code can arrive while a linked
callee is on the wasm stack. The table moves when it grows, so a cell must hold an index and not a
base. A poll on a backward branch has to survive a tail call, or a hot loop stops being preemptible.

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
