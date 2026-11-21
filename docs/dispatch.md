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
reads zero, and it holds all 64 bits because a pc above the first 4 GiB chunk is not the block 4 GiB
below it. The payload is `((region + 1) << 12) | block`: the region number indexes the wasm table of
functions, and the block number is passed to that function, which opens with a `br_table` on it to
reach the right block. A lookup that finds an empty slot is not an error: it means no translation
starts at this pc, and the host translates the page the pc is on and resumes.

The base and the slot mask are not constants in the code: they are two words at `TABLE_AT` (0x130)
that the lookup loads before it probes, because the host moves the table when it grows.

## What fills it

One slot per block start. A block is a run of guest instructions with one way in and one way out: it
ends at the first instruction that transfers control. Every place something can jump to must start a
block, because a wasm branch can only name a label, and a label only exists at a block start.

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

A block belongs to one region: the first one whose discovery reaches it. Entry points are taken real
ones first - the ELF entries, function symbols, call targets and the unwind tables - and the
addresses only a stored value reaches last, so a guess can only claim code that nothing better did.
A later region that reaches a block another already holds stops there and takes the dispatcher to it
instead of emitting a second copy. One start used to be one block in every region that reached it:
bun discovered 10,548,016, `/usr/bin/git` 237,262 for 172,561 distinct addresses, `python3` 210,987
for 204,559, `/bin/cat` 9,431 for 8,117. The copies cost more than their bytes, because a region
ends where the next one begins and every exit shuffles the register file through the dispatcher:
git was 897,381 instructions emitted for 668,056 distinct ones, gh 5,066,681 for 3,351,894.

The table is two slots per block, rounded up to a power of two, because it is open-addressed and the
probes have to be short. By that rule bun asks for 2^24 slots, 268 MB of a table that holds 4,211,728
entries. For scale, gh is 3,351,894 instructions in 39,090 regions and takes a 2^22-slot table, 33 MB
of its 336 MB module (267 MB of code and 68 MB of data, 80 bytes of wasm per guest instruction).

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

The arena ends at `MMAP_BASE` (0x4000_0000), so 2^25 slots of 16 bytes is the largest table there is,
and the arena is inside the first 4 GiB memory, which every module carries whatever else it does.

## What it costs, and what stops bun

V8 refuses any module over 1 GiB, measured: `buffer source exceeds
maximum size of 1073741824`, and 800 MB compiles while 1.6 GB does not load at all. It also caps a
module at 1,000,000 functions, which is one per region. At 80 bytes of wasm per instruction, bun's
21M instructions are about 1.6 GB of code, so a whole-image translation of bun cannot exist whatever
the table holds. `biome` fails at `new WebAssembly.Module` for what looks like the same reason.

bun translates in 9 seconds into a 1.48 GB module, 17,535,343 instructions in 85,910 regions,
against a `.text` of 20,989,529 words. Before a block belonged to one region the same translation
was 3.43 GB and 46,077,209 instructions, 2.2x the words the image holds, because a pointer entry
inside a function made the discovery walk re-emit the rest of that function. The table is 268 MB of
what is left, a fifth of it, and the code is 1.14 GB: still over the limit, so the whole-image path
cannot carry bun however small the table gets.

The way through that is the mechanism the host already uses for a library the guest jumps into:
translate the entry page, then every other page the first time control reaches it. Blocks, slots,
module bytes and translation time then follow the code that runs rather than the code in the file.
The cost is one page translation per page reached, which is why the whole-image path should stay for
images that fit comfortably inside the module limit.

## Making the table smaller

A slot is only needed for a pc the dispatcher can be handed, and the dispatcher is not involved in
most jumps. A branch whose target is another block of the same region is a wasm `br` to that block's
label: the address never becomes a value. What the emitted code hands over is narrower:

- the entry,
- every pc a region returns (`emit_jump` outside the region, call targets, syscall fallthroughs),
- every post-`bl`/`blr` address, because a `ret` produces them from a register,
- every address a computed jump can reach that we can name statically: function symbols, code
  addresses in writable data, `adrp` + `add` constants.

For bun that set is about 1.16M addresses: 63,351 call targets, 1,100,201 post-call addresses, 703
syscall fallthroughs, plus the entry and the pointer entries. A tenth of the block starts. A table
for those is 2^22 slots at two per entry, 64 MiB at the size a slot is now, and it is smaller than
what gh takes today.

The risk is `br`, and only `br`. A switch compiles to a table of addresses in read-only data, and the
targets are places inside a function, which no static set of ours names. Those blocks would get no
slot, and the cost of that is the fallback: the lookup misses, the host translates the page the pc is
on, inserts an entry, and the entry stays for the rest of the process. So an unnamed target costs one
page translation the first time and nothing after it, not a translation per execution. The trade is
therefore about how many distinct unnamed targets a program has, and the price of each is a page
module compile.

Three ways to answer that, none of them done:

1. Recognise the switch idiom in the code (bounds check, table load, `br`) and read the table's
   targets out of the image. Precise, moderate work, covers compiler-emitted switches.
2. Scan read-only data for words that look like code addresses or offsets from where they sit, and
   take those as candidates. Much less work, over-inclusive, and the false positives cost table space
   and can split real blocks if they are allowed to become entries, so they would have to be filtered
   against addresses that already start a block.
3. Leave the unnamed ones on the fallback, which is correct today and already the path a jump into an
   untranslated library page takes.

Neither helps code that builds its jump tables in memory, such as a JavaScript engine's own JIT:
those pages are generated code and already go through the lazy path.

Two smaller multipliers, independent of any of that: a slot can be 8 bytes when the guest's address
space is a single 4 GiB chunk, since the 64-bit tag only exists to tell two pcs 4 GiB apart; and one
and a quarter slots per entry rather than two still leaves short probes.
