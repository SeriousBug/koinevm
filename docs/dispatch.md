# The dispatch table

How a guest branch becomes wasm code, what the table costs, and what would make it smaller.

## What it is for

A guest program jumps to addresses. Most of those are in the instruction itself ("jump 40 bytes
forward"), but three kinds are values at run time: `ret`, a computed jump (`br`, which is what a
`switch` compiles to), and a call through a register (`blr`). wasm cannot jump to an address at all:
a branch names a label written inside the function, and a call names a function or indexes the wasm
table of functions by number.

So the translated code does not jump. It returns the pc to a dispatcher, a single wasm function that
loops: look the pc up, call the wasm function the entry names, take the pc it hands back, repeat.
The lookup is the dispatch table, an open-addressed hash table in the guest's own linear memory at
`TABLE_BASE` (0x2000_0000), because the probe is emitted as ordinary loads.

A slot is 16 bytes: `[u32 payload][u32 pad][u64 tag]`. The tag is `(pc >> 2) + 1`, so an empty slot
reads zero, and it holds all 64 bits, because two pcs a whole `pc >> 2` key apart are two blocks and
the tag has to say which. The payload is `((region + 1) << 12) | block`: the region number indexes the wasm table of
functions, and the block number is passed to that function, which opens with a `br_table` on it to
reach the right block. A lookup that finds an empty slot is not an error: it means no translation
starts at this pc, and the host translates the page the pc is on and resumes.

The base and the slot mask are not constants in the code: they are two words at `TABLE_AT` (0x130)
that the lookup loads before it probes, because the host moves the table when it grows.

## What fills it

A block is a run of guest instructions with one way in and one way out: it ends at the first
instruction that transfers control. Every place something can jump to must start a block, because a
wasm branch can only name a label, and a label only exists at a block start.

A block belongs to one region: the first one whose discovery reaches it. Entry points are taken real
ones first - the ELF entries, function symbols, call targets and the unwind tables - and the
addresses only a stored value reaches last, so a guess can only claim code that nothing better did.
A later region that reaches a block another already holds stops there and takes the dispatcher to it
instead of emitting a second copy. One start used to be one block in every region that reached it:
bun discovered 10,548,016, `/usr/bin/git` 237,262 for 172,561 distinct addresses, `python3` 210,987
for 204,559, `/bin/cat` 9,431 for 8,117. The copies cost more than their bytes, because a region
ends where the next one begins and every exit shuffles the register file through the dispatcher:
git was 897,381 instructions emitted for 668,056 distinct ones, gh 5,066,681 for 3,351,894, bun
46,077,209 for 17,535,343.

That makes the count large for a big program. bun's `.text` is 84 MB:

| | bun |
|---|---:|
| instruction words in `.text` | 20,989,529 |
| terminators (20.5% of the words) | 4,306,371 |
| `bl` sites / distinct call targets | 1,037,211 / 63,351 |
| distinct post-call addresses | 1,100,201 |
| `svc` | 703 |
| block starts the translator discovers | 4,211,728 |

Two instructions per block. Every conditional adds two starting points, the place it jumps to and the
place after it, and every call adds its target and its return address.

Not every block needs a slot. A slot is for a pc the dispatcher can be given, and a branch to another
block of the same region is a `br` to that block's label: the address never becomes a value. What can
be given to the dispatcher is narrower, and the emitter records it as it goes:

- every region's first block, because an indirect call (`blr`, a function pointer in data) names a
  function from a register and nothing static says which,
- every block that is an entry point for the same reason: a function symbol, a call target, an
  address built by `adrp` + `add` or stored in writable data,
- every pc a region returns (`emit_jump` outside the region, call targets, syscall fallthroughs, the
  target a poll resumes at),
- every post-`bl`/`blr` address, because a `ret` produces them from a register.

For `/usr/bin/git` that is 90,396 of its 172,561 block starts, for gh 315,452 of 778,489, for
python3 92,474 of 204,559, for bun 1,531,546 of 4,211,728. A pc with no slot is not an error: the
lookup misses and the pc takes the fallback described below.

The table is two slots per entry, rounded up to a power of two, because it is open-addressed and the
probes have to be short. By that rule bun asks for 2^22 slots, 64 MiB of a 1.37 GB module, and gh for
2^20, 16 MiB of 336 MB (267 MB of code and 68 MB of data, 80 bytes of wasm per guest instruction).
Before entries were counted rather than blocks, those two were 2^24 and 2^21, 256 MiB and 32 MiB.

## Reading the table back

A slot's pad word says why the slot exists and, when the module was translated with `--track-slots`
(`KOINEVM_TRACK_SLOTS=1` through `tools/run-rootfs.sh`), the dispatcher marks a slot the first time it
names it. `KOINEVM_CENSUS=1` prints the table when the run ends, one row per reason, used over held:

| python3, `sum(range(200000))` | used | held |
|---|---:|---:|
| elf entry | 2 | 2 |
| unwind table | 476 | 4,189 |
| call target | 1,044 | 3,374 |
| `adrp`+`add` | 1 | 18 |
| data word | 12 | 88 |
| returned pc | 8,862 | 84,803 |
| page target | 289 | 289 |
| page other | 931 | 11,970 |

Two things it says. Return addresses are 84,803 of those slots, one per call site and per jump across
regions, and the run dispatches to 8,862 of them; entry points are a twelfth of the table and are used
unevenly (`git status` reaches 58 of its 1,721 unwind-table starts and 664 of its 4,698 call
targets, and `python3` 476 and 1,044). And a page translated at run time takes 289 slots for the
addresses that asked for it and 11,970 for the rest of its blocks, of which the run dispatches to
931: a page module follows the same rule the image does, and the slots that rule leaves out cost a
page translation only where a `br` lands on one.

## Growing it

The table doubles when it passes three quarters full (`host/pages.mjs`, `grow`). The rig is a
translation that starts at half full and a program that goes on translating pages as it runs, so the
host adds entries for the pages nothing had translated when the module was built. The smallest table
is 2^14 slots, small enough that a program of a few thousand blocks grows its table as it pulls in
glibc, which is how the growth path is exercised by an ordinary run.

The new table is built fresh from the entries the old one holds, in memory no slot of the old one
touches: generations are taken from the bottom of the arena up, one after the last, and only the
mask and base words change, which is why the lookup reads them instead of holding them. A key's new
home is its old one or its old one plus the old slot count, since the mask only gains a bit, so the
rebuild never has to divide a 64-bit key.

A rebuild from the live entries also mends a probe chain that `clearDispatch` cut: clearing zeroes a
slot, and a key that had probed past it is then unreachable, which costs a page translation rather
than a wrong answer. `KOINEVM_TRACE_TABLE=1` prints each growth.

The arena ends at the link-cell arena (0x3e00_0000), below `MMAP_BASE` (0x4000_0000), so 2^24 slots
of 16 bytes is the largest table there is, and the arena is inside the bottom 4 GiB of the one
memory, which every module carries whatever else it does.

## What a pc without a slot costs

The risk is `br`, and only `br`. A switch compiles to a table of addresses in read-only data, and the
targets are places inside a function, which no static set of ours names. Those blocks have no slot,
and the cost is the fallback: the lookup misses, the host translates the page the pc is on, inserts
an entry, and the entry stays for the rest of the process. So an unnamed target costs one page
translation the first time and nothing after it, not one per execution.

That price, measured over five programs with the page modules trimmed the same way as the image, is
between nothing and five extra translations in a whole run, for a tenth to a quarter of the table:

| | slots before | slots now | misses before | misses now |
|---|---:|---:|---:|---:|
| `python3 -c 'print(sum(range(200000)))'` | 121,905 | 104,733 | 289 | 289 |
| `git status` of a small repo | 109,788 | 98,596 | 79 | 79 |
| `rg -c . /etc/services` | 81,347 | 64,023 | 201 | 206 |
| a bash loop of 2,000 iterations | 50,962 | 38,448 | 104 | 104 |
| `nvim --version` | 128,285 | 108,640 | 322 | 323 |

`tests/tables.sh` is the fixture for it: a sixteen-arm `switch` and a `goto *` through addresses the
image keeps in data, where the first asks for sixteen pages while the guest runs, one per arm, and
the second asks for none. The trade is
about how many distinct unnamed targets a program has, and the price of each is a page module
compile - of the whole page the target is on, since that is the unit the host caches a translation
by, so several unnamed targets in one page are several translations of it.

Three ways to answer that, none of them done:

1. Recognise the switch idiom in the code (bounds check, table load, `br`) and read the table's
   targets out of the image. Precise, moderate work, covers compiler-emitted switches.
2. Scan read-only data for words that look like code addresses or offsets from where they sit, and
   take those as candidates. Much less work, over-inclusive, and the false positives cost table space
   and can split real blocks if they are allowed to become entries, so they would have to be filtered
   against addresses that already start a block.
3. Leave the unnamed ones on the fallback, which is correct today and already the path a jump into an
   untranslated library page takes. This is what the table does now.

None of them helps code that builds its jump tables in memory, such as a JavaScript engine's own JIT:
those pages are generated code and already go through the lazy path.

## What a region exit costs

A region hands back the next pc and nothing else, an `i64.const` and a `return`, about ten bytes.
The guest's register file is the module's globals: 33 `i64` for x0..x30, sp and nzcv, then 32
`v128`, defined by the image and exported so a page module can import the same ones.

It used to be the region's parameter list, 65 values in and 65 out. That cost about 135 bytes at
every exit site and, much worse, about 21 ns of every call: a `call_indirect` carrying the register
file measured 22.6 ns against 1.3 ns for the same work carrying nothing. `KOINEVM_EXITS=1` counts
the sites by what made them, over the module and over each page module a run translates:

| | python3 | git |
|---|---:|---:|
| poll, from a backward branch | 73,007 | 42,082 |
| call, from `bl` or `blr` | 63,489 | 63,592 |
| `ret` | 11,021 | 8,707 |
| branch or fallthrough into another region | 10,813 | 7,847 |
| `svc` | 395 | 247 |
| total | 158,725 | 122,475 |

Calls are not the largest source, polls are: every backward branch opens with a budget check whose
exit sits inside an `if`, and the shuffle inside it cost 212 bytes a site, which is why python3
translated with polls left out was 54.4 MB against 66.1 MB with them.

With the register file in globals, python3's module went from 66.1 MB to 49.8 MB and git's from
61.4 MB to 46.6 MB, and the runs got faster rather than slower, since the shuffle was paid per call:

| | before | after |
|---|---:|---:|
| `python3 -c 'print(sum(range(200000)))'` | 2,285 ms | 1,508 ms |
| a call-heavy python loop | 2,513 ms | 1,653 ms |
| `git --version` | 366 ms | 281 ms |
| a bash loop of 2,000 iterations | 964 ms | 674 ms |

Re-measured on the build of 2026-11-22, after later emitter work, the modules are about half of that
again:

| | guest instructions | wasm | per instruction |
|---|---:|---:|---:|
| `/usr/bin/git` | 668,056 | 22.5 MB | 33.7 bytes |
| `/usr/bin/python3.11` | 670,191 | 26.6 MB | 39.7 bytes |
| `/bin/true` and its `ld.so` | 31,993 | 1.30 MB | 40.6 bytes |

The 68 and 80 bytes per guest instruction quoted above for bun and gh date from before those changes
and have not been re-measured: neither binary is in the tree. Take the rate as 34 bytes per guest
instruction and 40 for code that carries vectors, and a module as four to six bytes of wasm per byte
of guest instructions.

A register read is a `global.get` now instead of a `local.get`: 0.203 ns per access against 0.099 in
a register-only loop, about 0.31 ns more per guest instruction. An imported global is slower still,
0.364 ns, which is why the image defines the file and a page module imports it rather than the
other way round. The FPCR and the poll's counter are globals for the same reason.

A `return_call_indirect` straight to the next region did not help while the register file was the
region's parameter list, because a tail call pushes its arguments in the caller too, and that push
was the cost. The file is in globals now, so a tail call carries one i32 block index and nothing
else, and the argument no longer holds. What is left to remove at a transfer is the hash probe, the
`SHADOW_PC` store the dispatcher makes on every dispatch, and the callee's prologue. `docs/todo.md`
has that thread.

## What it costs, and what stops bun

V8 refuses any module over 1 GiB, measured: `buffer source exceeds
maximum size of 1073741824`, and 800 MB compiles while 1.6 GB does not load at all. It also caps a
module at 1,000,000 functions, which is one per region. `biome` fails at `new WebAssembly.Module` for
what looks like the same reason.

bun translates in 9 seconds into a 1.37 GB module, 17,535,343 instructions in 85,910 regions,
against a `.text` of 20,989,529 words. Before a block belonged to one region the same translation
was 3.43 GB and 46,077,209 instructions, 2.2x the words the image holds, because a pointer entry
inside a function made the discovery walk re-emit the rest of that function. Code is 1.19 GB of what
is left, 68 bytes per instruction: still over the limit, so the whole-image path cannot carry bun
however small the table gets.

The way through that is the mechanism the host already uses for a library the guest jumps into:
translate the entry page, then every other page the first time control reaches it. Blocks, slots,
module bytes and translation time then follow the code that runs rather than the code in the file.
The cost is one page translation per page reached, which is why the whole-image path should stay for
images that fit comfortably inside the module limit.

Compilation follows module bytes on V8, measured on this machine: `new WebAssembly.Module` takes
0.36 ms per MB when it decodes and defers the bodies, and 4.5 ms per MB with
`--no-wasm-lazy-compilation`. gh's 480 MB took 186 ms and 2.3 s before its blocks stopped being
copied and 335 MB takes 121 ms and 1.5 s now, so the wait follows the module: what was a copy of code
the image already held was a third of the startup.
