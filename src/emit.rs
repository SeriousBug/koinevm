//! Turns a decoded guest image into a wasm module.
//!
//! Decisions the rest of the system depends on:
//!
//! * Guest AArch64 state lives in wasm locals: x0-x30, sp and the packed NZCV word are parameters
//!   and results of every translated region. The host engine is the register allocator.
//! * A region is the set of blocks reachable from one entry point through non-call edges. One wasm
//!   function per region, one nested `block` per guest block, a `br_table` on a local pc. Direct
//!   branches inside a region are plain `br`s; everything else returns the next pc to the
//!   dispatcher, which indexes a guest-PC-keyed table of region functions.
//! * Calls, returns and computed jumps keep wasm stack depth constant: a static call tail-calls its
//!   cached target, and everything else returns the next pc to the dispatcher. Guest recursion is
//!   bounded by the guest stack in linear memory, as a kernel bounds it, and indirect control flow
//!   needs no special case.
//! * Guest addresses are linear-memory offsets. With `bounds_check` on, every access compares the
//!   full 64-bit address against the memory size, so an address above 4 GiB traps instead of
//!   silently aliasing low memory.

use crate::decode::*;
use crate::elf::{Elf, ET_EXEC, PF_W, PF_X};
use crate::wasm::op::*;
use crate::wasm::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

pub const NR: u32 = 33; // x0..x30 (0..30), sp (31), nzcv (32)
/// v0..v31, the SIMD/FP register file: 128-bit values, first vector parameter at NVEC0.
pub const NVEC: u32 = 32;
pub const NVEC0: u32 = NR; // 33
/// The last parameter of a region is the block index to start at, so a guest return can resume at
/// any block rather than only at the region entry.
pub const P_ENTRY: u32 = NR + NVEC; // 65
pub const L_PC: u32 = P_ENTRY + 1; // 66
pub const L_T0: u32 = L_PC + 1;
pub const L_T1: u32 = L_T0 + 1;
pub const L_T2: u32 = L_T1 + 1;
pub const L_T3: u32 = L_T2 + 1;
pub const L_T4: u32 = L_T3 + 1;
pub const L_TI: u32 = L_T4 + 1;
/// The scratch 128-bit values for the sequences that need more than one vector live at a time.
pub const L_V0: u32 = L_TI + 1;
pub const L_V1: u32 = L_V0 + 1;
pub const L_V2: u32 = L_V1 + 1;
pub const L_V3: u32 = L_V2 + 1;
pub const L_V4: u32 = L_V3 + 1;
/// A vector register number that names `L_V4`, so a value the code built rather than read from the
/// register file can be an operand of the helpers that take a register: the by-element forms are the
/// case, where one operand is a lane broadcast and nothing else touches `L_V4`.
pub const SCRATCH_V: u32 = L_V4 - NVEC0;
/// Two scalars wide enough that an f32 can go through them exactly, for the sequences that need a
/// temporary in the middle of a floating point operation.
pub const L_F0: u32 = L_V4 + 1;
pub const L_F1: u32 = L_F0 + 1;
/// Where an f32 waits while FPCR's settings are applied to it.
pub const L_S0: u32 = L_F1 + 1;
/// The poll's budget while a region runs: a local, because a backward branch decrements it and a
/// mutable global would have to be written through to memory every iteration. A region starts it
/// from the thread's own `poll_counter` global and hands what it has left back when it returns.
pub const L_POLL: u32 = L_S0 + 1;
/// Where a `blr` looks its target up in the dispatch table: the table's base, its mask, and the slot
/// the probe is at.
pub const L_TA: u32 = L_POLL + 1;
pub const L_TB: u32 = L_TA + 1;
/// The guest's register file: x0..x30, sp and nzcv as `i64`, then v0..v31 as `v128`, one mutable
/// global each. wasm passes parameters by value, so a region that carried them in its signature
/// paid about 21 ns of shuffling at every call; as globals they cost a load or a store where they
/// are named and nothing at all where control crosses to the next region. The image defines these
/// and exports them, because a page module is an instance of its own and has to name the same
/// registers.
pub const G_X0: u32 = 0;
pub const G_SP: u32 = 31;
pub const G_NZCV: u32 = 32;
pub const G_V0: u32 = 33;
/// The low half of the FPCR the guest last wrote. A region prologue refreshes it from the shadow,
/// and `msr fpcr` writes both, so every FP instruction reads a register that follows the guest.
/// Reading the shadow at each operation instead would be a load per operation where this is a
/// global read, and the shadow still decides what a region sees first: a callee that writes FPCR
/// returns through the dispatcher, and every image is its own module, whose regions reload the
/// shadow as they start.
pub const G_FPCR: u32 = G_V0 + NVEC;
/// The FPCR fields that change what an FP instruction computes. RMode is the rounding, and both
/// others are single bits: FZ flushes denormals, DN makes every NaN result the default one.
const FPCR_RMODE_SHIFT: u32 = 22;
const FPCR_FZ: u32 = 1 << 24;
const FPCR_DN: u32 = 1 << 25;
/// Where the trace writes the vector file, one 16-byte value per register.
pub const SHADOW_V0: u64 = 0x600;/// The sixteen bytes an access that crosses from one memory into the next is copied through. The
/// engine block ends at 0x1000 and nothing else lives above the vector shadow, so this costs no
/// guest address: the page table says the page is unmapped.
pub const SCRATCH: u64 = 0x800;


pub const SHADOW: u64 = 0x0;
pub const SHADOW_SP: u64 = SHADOW + 31 * 8;
pub const SHADOW_NZCV: u64 = SHADOW_SP + 8;
pub const SHADOW_PC: u64 = SHADOW_NZCV + 8;
pub const SHADOW_TP: u64 = SHADOW_PC + 8;
/// Where the guest continues after a syscall the host had to answer: the instruction after the
/// `svc`, which the run's own exit path cannot report because it names the block it was in.
pub const SHADOW_RESUME: u64 = 0x118;
/// Trace mode ring buffer of dispatched guest pcs: a count at RING_IDX and 256 slots at RING.
pub const RING_IDX: u64 = 0x1fc;
pub const RING: u64 = 0x200;
/// FPCR and FPSR live where a guest read returns what a guest write put there.
pub const SHADOW_FPCR: u64 = 0x120;
pub const SHADOW_FPSR: u64 = 0x128;
/// What the guest is told about the machine. DCZID_EL0 has DZP set, so no `dc zva` in `memset`.
/// The cache line is 64 bytes. ID registers describe plain AArch64 with FP and ASIMD, and no LSE,
/// no crypto, no SVE.
pub const CTR_EL0_VALUE: u64 = 0x8444_c004;
pub const DCZID_EL0_VALUE: u64 = 0x10;
pub const MIDR_EL1_VALUE: u64 = 0x410f_d034;
pub const ID_AA64PFR0_VALUE: u64 = 0x0000_0000_00ff_0011;
pub const ID_AA64ISAR0_VALUE: u64 = 0;
// Address space plan. The guest's whole map is the linear memory, so the layout is fixed and the
// same for every process: control block, soft page table, dispatch table, images, heap, stack.
//
//   0x00000000  control block: register shadow, trace ring
//   0x00001000  soft page table, one byte per 4 KiB page (1 MiB, covers 4 GiB)
//   0x00400000  images: non-PIE ET_EXEC link here, PIE and shared objects are placed here
//   0x20000000  dispatch table arena (256 MiB)
//   0x30000000  static-call link cells and dispatch maps (256 MiB, ending where `mmap` begins)
//   ...         heap grows up from the end of the images, mmap areas grow down from the stack
//   mem_size - stack reserve - 4 KiB   stack, growing down
/// One PTE byte per 4 KiB page.
pub const PTE_PAGES: u64 = 1 << 20;
/// Halfway up the address space, in the gap between the loader and the arena `mmap` fills: the
/// table is twice the size of the largest image, and where the images go is the toolchain's to
/// choose, so the two cannot share a corner of the map.
pub const TABLE_BASE: u64 = 0x2000_0000;
/// A dispatch slot is `[u32 payload][u32 pad][u64 tag]`: payload 0 is empty, else `region + 1` in
/// the twenty bits above the block index, and the tag is `pc >> 2` plus one, so it is never zero.
/// The tag holds the whole 64-bit address: a pc above the first chunk is a different block from the
/// one 4 GiB below it, and a key of 32 bits would make them one slot.
///
/// The pad word is not for the lookup. It holds why the slot exists (one of `CAT_*` at byte 0) and
/// whether the dispatcher has ever named it (byte 1), which is what says whether the slot earned its
/// bytes: a table read at the end of a run is a census of the pcs a program really dispatches to.
pub const TABLE_SLOT: u64 = 16;
/// Where in a slot the category and the used flag sit.
pub const SLOT_CATEGORY: u64 = 4;
pub const SLOT_USED: u64 = 5;

/// Why a pc has a slot. The first six are the sources of an entry point, in the order `sites` trusts
/// them, and `CAT_RETURNED` is a pc the emitted code hands to the dispatcher that nothing called an
/// entry. The last two names are for what the host writes into the slots a page translated at run
/// time takes: the address that asked for the page, and the rest of its blocks.
pub const CAT_ELF: u8 = 0;
pub const CAT_SYMBOL: u8 = 1;
pub const CAT_UNWIND: u8 = 2;
pub const CAT_CALL: u8 = 3;
pub const CAT_ADRP: u8 = 4;
pub const CAT_DATA: u8 = 5;
pub const CAT_RETURNED: u8 = 6;
/// The names the host prints a census under, which it reads from the module's metadata.
pub const CAT_NAMES: [&str; 9] = [
    "elf entry",
    "function symbol",
    "unwind table",
    "call target",
    "adrp+add",
    "data word",
    "returned pc",
    "page target",
    "page other",
];
/// The conventions a module and this host share that are not visible in the module's own types: the
/// shape of the import that carries a syscall, what the entry points mean, and what a module's cells
/// and maps take of the arena, which the host counts to keep two translations apart. A module from
/// another build of the translator holds the older ones, and a cached one has to be refused rather
/// than run.
pub const ABI: u32 = 4;
/// How far a slot index is shifted to get its address, which the dispatcher does in a wasm shift.
pub const TABLE_SLOT_SHIFT: u32 = 4;
/// Bits of the payload the block index takes, below the region. A region is emitted in pieces of at
/// most 512 blocks, so twelve is eight times what one region can hold.
pub const BLOCK_BITS: u32 = 12;
pub const BLOCK_MASK: u32 = (1 << BLOCK_BITS) - 1;
/// The smallest table any image is given. A table is two slots for every block its image holds,
/// rounded to a power of two, and the floor is only there to keep a very small program's table from
/// being resized the moment it jumps into glibc: the host grows it either way, so this is a floor on
/// how often that happens rather than on what the image may contain.
pub const TABLE_MIN_SLOTS: u64 = 1 << 14;
/// Static-call cells take the top of the old dispatch arena. Their payloads index the process's own
/// wasm table, so the host allocates a fresh range for each module and never shares one between two
/// modules in the same address space.
///
/// What that range holds is kept for good: a runtime that writes its own code pages makes the
/// translation of one stale, and the next translation of it takes a range of its own. The arena is
/// what a run has across all of them, so it is sized like the code space of the runtimes that do
/// this rather than like one program's text.
pub const LINK_BASE: u64 = 0x3000_0000;
pub const LINK_END: u64 = MMAP_BASE;
/// The most the table may hold, below the link-cell arena.
pub const TABLE_MAX_SLOTS: u64 = (LINK_BASE - TABLE_BASE) / TABLE_SLOT;
/// Where the table's base and its slot mask sit, as two words, for the lookup to read before it
/// probes. The host grows the table while the guest is stopped and doubling moves it, so neither can
/// be a constant in the code the dispatcher runs.
pub const TABLE_AT: u64 = 0x130;
/// The last dispatch slot the probe resolved to, or zero. A `blr` and a `ret` name their target at
/// run time, so no cell can be linked ahead for them; the slot the last one landed in is what a loop
/// asks for again, and the tag stored in the table validates it before it is used.
pub const DISPATCH_CACHE: u64 = DISPATCH_CACHE_AT;
pub const DISPATCH_CACHE_AT: u64 = 0x138;
/// Regions in the wasm table: a dispatch word holds `slot + 1` in the twenty bits above the block.
/// One million regions is twelve times what the largest library in the tree needs.
pub const TABLE_SLOTS_MAX: u32 = (1 << (32 - BLOCK_BITS)) - 1;
/// PoC simplification against a real kernel's randomized layout: images start at fixed addresses.
/// The program at 4 MiB, its dynamic loader well above the heap, `mmap` in between.
pub const IMAGE_BASE: u64 = 0x400000;
/// The first page of the first chunk is the engine's: the register shadow, the trace ring and the
/// scratch a straddling access copies through. An image is placed above it however low it was
/// linked.
pub const ENGINE_LOW: u64 = 0x1000;
pub const INTERP_BASE: u64 = 0x1000_0000;
pub const MMAP_BASE: u64 = 0x4000_0000;

pub mod pte {
    /// There is a mapping on the page, whatever it allows: `PROT_NONE` is mapped and nothing else.
    pub const MAPPED: u8 = 1;
    pub const WRITABLE: u8 = 2;
    pub const EXECUTABLE: u8 = 4;
    /// The page holds at least one translated block, so `mprotect` or a write has something to drop.
    pub const TRANSLATED: u8 = 8;
    pub const READABLE: u8 = 16;
    /// What a load and a store each need a page to allow.
    pub const LOAD: u8 = MAPPED | READABLE;
    pub const STORE: u8 = MAPPED | WRITABLE;
}

/// What a trap was about. A fault is the guest's own doing and names the address it touched, which
/// is what a kernel's page fault handler answers; a refusal is the translator's, and the run stops
/// there with the state it was in because there is no instruction to run.
pub mod trap {
    /// An address at or above the linear memory: a 64-bit address whose high half wrapped.
    pub const RANGE: i32 = 1;
    /// `sp` named a page that is not mapped writable.
    pub const STACK: i32 = 2;
    pub const REFUSED: i32 = 3;
    /// A load from a page the guest has not mapped.
    pub const READ: i32 = 4;
    /// A store to a page that is not mapped, or not writable.
    pub const WRITE: i32 = 5;
}

/// Thirty-two 4 GiB memories, a hundred and twenty-eight gigabytes of address space. A program that
/// reserves a region of its own needs one of them for its own heap and images, and a run of free
/// addresses above that long enough for the reservation itself: a wasm engine asks for ten
/// gigabytes in one piece, and a browser or a bundler asks for several of them, each in one piece
/// and each with its own guard.
pub const DEFAULT_MEM_PAGES: u32 = 2 * 1024 * 1024;
pub const STACK_RESERVE: u64 = 8 * 1024 * 1024;

/// A wasm32 linear memory holds at most 4 GiB, so a guest address space bigger than that is a
/// sequence of them: the top bits of an address name the memory and the low 32 bits are the offset
/// inside it. Every address below `CHUNK_BYTES` is served by the inline path, and the rest go
/// through a helper, because wasm names the memory in the instruction rather than taking it off
/// the stack.
pub const CHUNK_BYTES: u64 = 1 << 32;
pub const CHUNK_PAGES: u32 = 1 << 16;
/// The most memories a run has: 64 of them address 256 GiB, and every one past the first costs a
/// helper call on the paths that reach it.
pub const CHUNK_MAX: u32 = 64;

/// The name a chunk's memory is exported and imported under: the first is the one the engine keeps
/// its state in, and the rest are the address space above it.
fn mem_export(k: u32) -> (String, u8, u32) {
    let name = if k == 0 { "mem".to_string() } else { format!("g{k}") };
    (name, 2, k)
}

fn chunks_of(mem_pages: u32) -> u32 {
    ((mem_pages + CHUNK_PAGES - 1) / CHUNK_PAGES).max(1)
}

/// The part of the fixed layout that a page translated while the guest runs has to agree with the
/// image it joins.
pub struct Plan {
    pub chunks: u32,
    /// The first memory's size: the whole address space when there is one chunk, and a full 4 GiB
    /// when there are more, because the address that picks a chunk is the boundary itself.
    pub chunk0_pages: u32,
    /// The whole guest address space, which is what a 64-bit address is checked against.
    pub mem_size: u64,
    pub pte_base: u64,
    pub stack_floor: u64,
    pub stack_top: u64,
}

pub fn plan(cfg: &Config) -> Result<Plan, String> {
    let chunks = chunks_of(cfg.mem_pages);
    if chunks > CHUNK_MAX {
        return Err(format!(
            "{} pages is {chunks} chunks of 4 GiB, and the most a module declares is {CHUNK_MAX}",
            cfg.mem_pages
        ));
    }
    let mem_size = cfg.mem_pages as u64 * 65536;
    // The stack belongs to the first memory, so the pages above it are memory the guest can still
    // map: an address space that grew does not move the stack.
    let stack_top = (mem_size.min(CHUNK_BYTES) - 0x1000) & !0xf;
    let stack_floor = stack_top - STACK_RESERVE;
    // One byte per 4 KiB page for every chunk, contiguous, because an address picks its entry with
    // `addr >> 12` whatever chunk it is in: the high bits of the address are already the offset of
    // that chunk's part of the table. It sits below the stack, out of the arena's reach.
    let pte_base = (stack_floor - chunks as u64 * PTE_PAGES) & !0xfff;
    let chunk0_pages = if chunks == 1 { cfg.mem_pages } else { CHUNK_PAGES };
    Ok(Plan { chunks, chunk0_pages, mem_size, pte_base, stack_floor, stack_top })
}

pub struct Config {
    pub bounds_check: bool,
    pub mem_pages: u32,
    /// Write the register shadow on every dispatch, so a trap can report guest state.
    pub trace: bool,
    /// The guest addresses the per-instruction trace covers, so a program too big to trace whole
    /// can be traced where the question is. Both ends are inclusive of `from` and exclusive of `to`.
    pub trace_from: u64,
    pub trace_to: u64,
    /// Report every branch and return the guest takes, which is enough to find a loop that never
    /// ends without the cost of tracing every instruction. A loop needs a transfer backwards, and
    /// a transfer is a branch or a return, however the guest reached it.
    pub trace_loops: bool,
    /// Translate what decodes and trap at what does not, instead of refusing the whole image. This
    /// is how `scan` measures the gap, and how a run gets far enough to say what it is missing.
    pub allow_undefined: bool,
    /// Have the dispatcher put a mark in a slot the first time it names it, so a table read at the
    /// end of a run says which entries the run really used. One store per dispatch, off by default.
    pub track_slots: bool,
    /// Emit the image's data and the machinery a run needs, and none of its code: every page is
    /// translated while the guest runs, the entry page first. What the module carries is the address
    /// space, the stack, the dispatch table and the dispatcher, so what a run costs follows what it
    /// executes rather than what the file holds.
    pub lazy: bool,
}

pub(crate) struct Block {
    pub(crate) addr: u64,
    pub(crate) insns: Vec<(u64, Insn)>,
    /// The pc this block returns to, when it is the body of a callee inlined at the one call site
    /// that reaches it. A `ret` here compares x30 against it and branches straight back, instead of
    /// handing the register file to the dispatcher and asking it for another region.
    pub(crate) ret: Option<u64>,
}

pub(crate) struct Region {
    pub(crate) blocks: Vec<Block>,
    pub(crate) index_of: HashMap<u64, usize>,
    /// Where a `br` finds the blocks of this region, by the pc of the `br`: one map per region,
    /// keyed on the pc of every block it holds, and every `br` here reads that one copy. A `br`
    /// whose value is a block of this region jumps there without leaving wasm. Empty when the
    /// region's map did not fit in the arena.
    pub(crate) maps: HashMap<u64, (u64, u32)>,
}

pub struct Stats {
    pub instructions: usize,
    pub regions: usize,
    pub wasm_bytes: usize,
    pub guest_bytes: usize,
}

pub struct Output {
    pub wasm: Vec<u8>,
    pub links: Vec<(u64, u64)>,
    pub entry: u64,
    pub sp: u64,
    pub mem_pages: u32,
    /// How many 4 GiB memories the guest's address space is carved into, which is what the host
    /// creates and what a page translated later has to agree with.
    pub chunks: u32,
    pub stats: Stats,
    pub code_lo: u64,
    pub code_hi: u64,
    /// The bytes of the arena the dispatch maps of this module took, which the host counts with the
    /// link cells so that no module translated later lands on them.
    pub maps: u64,
    /// The bytes of the arena this module's link cells took, from the base the host named.
    pub cells: u64,
    pub unsupported: Vec<(u64, String)>,
    /// Where the dynamic loader was placed, or zero when the program has none.
    pub interp_base: u64,
    /// The image pages that hold a block, sorted, which are the ones a dispatch word may have been
    /// written for. A page the guest makes writable afterwards has to have those words cleared, and
    /// only the translator knows where a block starts, so the list travels with the module.
    pub pages: Vec<u64>,
    /// The map the host has to maintain: where the page table is, where the heap and `mmap` areas
    /// start, and where the stack ends. The host reports these rather than assuming them.
    pub map: MapInfo,
}

pub struct MapInfo {
    pub pte_base: u64,
    /// The dispatch table, which the host patches when it translates a page at run time.
    pub table_base: u64,
    pub table_mask: u32,
    /// The slots the translation filled, which is the load the host's table starts at.
    pub table_live: u64,
    pub heap_base: u64,
    /// Where the heap has to stop: the loader, if there is one, sits above it.
    pub heap_limit: u64,
    pub mmap_base: u64,
    pub stack_floor: u64,
    /// The first address above the writable stack, which the page table and `/proc/self/maps` both
    /// name the same way: a program that reads the stack's end from the map and writes to the last
    /// byte of it must not walk off the pages the translation marked.
    pub stack_top: u64,
}

fn is_terminator(i: &Insn) -> bool {
    matches!(
        i,
        // A syscall ends the block so that the instruction after it is a block start, which is what
        // makes the address a run resumes at dispatchable.
        Insn::Svc
            | Insn::B { .. }
            | Insn::Bl { .. }
            | Insn::BCond { .. }
            | Insn::Cbz { .. }
            | Insn::Tbz { .. }
            | Insn::Br { .. }
            | Insn::Blr { .. }
            | Insn::Ret { .. }
    )
}

/// Whether an instruction's destination is a 64-bit form, which writes the low half and leaves the
/// upper half zero. Lane inserts are not in this list: they leave the rest of the register alone.
fn narrows_to_low_half(i: &Insn) -> bool {
    match *i {
        Insn::VecLd1 { q, .. }
        | Insn::VecStruct { q, .. }
        | Insn::VecLd1r { q, .. }
        | Insn::VecThreeSame { q, .. }
        | Insn::VecAcross { q, .. }
        | Insn::VecModImm { q, .. }
        | Insn::VecPermute { q, .. }
        | Insn::VecExt { q, .. }
        | Insn::VecTbl { q, .. } => !q,
        // `shll` widens into the whole register, so the q bit picks which half of the source it
        // reads rather than how much it writes, and the narrowing and widening float conversions
        // write all of the destination whichever half they take.
        Insn::VecTwoMisc { q, op, .. } => !q && !matches!(op, 0b10011 | 0b10110 | 0b10111),
        // The long and wide add and subtract forms widen into the whole destination, and so do the
        // long multiplies: q picks which half of a source they read, not how much is written. Only
        // the narrowing ones, addhn and its siblings, write the low half when q is clear.
        Insn::VecThreeDiff { q, op, .. } => {
            !q && !matches!(op, 0b00000 | 0b00010 | 0b00100 | 0b00110)
                && op & 0b10011 != 0b10000
        }
        Insn::VecShiftImm { q, op, .. } => !q && op != 0b10100,
        // The widening by-element forms write the whole destination too, whichever half of the
        // source they take.
        Insn::VecByElement { q, op, .. } => !q && !matches!(op, 0b0010 | 0b1010),
        Insn::FpDupElement { .. } | Insn::ScalarShift { .. } => true,
        _ => false,
    }
}

/// Whether control can continue at the next instruction after this one. The branch emitters end a
/// block with the taken path, so the fallthrough has to be emitted as a jump of its own when the
/// next instruction is not the region's next block: a page region reaches its blocks in the order
/// the control flow graph finds them, which is not the order the code runs in.
fn falls_through(i: &Insn) -> bool {
    matches!(i, Insn::BCond { .. } | Insn::Cbz { .. } | Insn::Tbz { .. } | Insn::Svc)
}

/// The eight-bit floating point immediate, expanded to the width of the register it lands in:
/// one sign bit, the exponent that says how large, and the four-bit fraction that says how much.
fn vfp_expand_imm(imm8: u32, n: u32) -> u64 {
    let bit = |i: u32| ((imm8 >> i) & 1) as u64;
    let (exp_bits, frac_bits) = if n == 64 { (11, 52) } else { (8, 23) };
    let repeat = exp_bits - 3;
    let exp = ((1 - bit(6)) << (exp_bits - 1)) | (bit(6) * ((1 << repeat) - 1) << 2) | (bit(5) << 1) | bit(4);
    let frac = (bit(3) << 3 | bit(2) << 2 | bit(1) << 1 | bit(0)) << (frac_bits - 4);
    (bit(7) << (n - 1)) | (exp << frac_bits) | frac
}

fn page_align(x: u64) -> u64 {
    (x + 0xfff) & !0xfff
}

/// Kick off at one block start, or any pc inside a block that the dispatcher can resume at.
/// Open addressing with linear probing, so a probe only has to skip slots taken by other blocks that
/// hashed to the same index.
///
/// A slot is for a pc the dispatcher can be given, not for every block: a branch to another block of
/// the same region is a `br` and never becomes a value. So a block gets one when it is an entry point
/// - an indirect call names one from a register - or when the emitted code hands its pc over, which
/// is what `handed` holds. A pc with no slot is not an error: the lookup misses, the host translates
/// the page it is on, and the entry that page's region takes is there for the rest of the process.
fn build_dispatch_table(
    regions: &[Region],
    failed: &[bool],
    handed: &BTreeSet<u64>,
    entries: &BTreeSet<u64>,
    category: &BTreeMap<u64, u8>,
) -> Result<(Vec<u8>, u32, u64), String> {
    // A region that only became a trap holds its first block and nothing else.
    let slot_of = |region: &Region, bad: bool, block_idx: usize| {
        let addr = region.blocks[block_idx].addr;
        block_idx == 0 || (!bad && (handed.contains(&addr) || entries.contains(&addr)))
    };
    let blocks: usize = regions
        .iter()
        .zip(failed)
        .map(|(r, &bad)| {
            (0..if bad { 1 } else { r.blocks.len() })
                .filter(|&i| slot_of(r, bad, i))
                .count()
        })
        .sum();
    // Two slots per block keeps the probes short, and the count is rounded up to a power of two so
    // that the mask that names a slot is one. This only has to hold the initial image: the host
    // grows the table while the guest runs, as the pages translated later fill it.
    let slots = (blocks as u64 * 2).next_power_of_two().max(TABLE_MIN_SLOTS);
    if slots > TABLE_MAX_SLOTS {
        return Err(format!(
            "{blocks} blocks needs more than the {TABLE_MAX_SLOTS} dispatch slots the arena holds"
        ));
    }
    let mask = (slots - 1) as u32;
    let mut live = 0u64;
    let mut table = vec![0u8; (slots * TABLE_SLOT) as usize];
    for (region_idx, region) in regions.iter().enumerate() {
        if region_idx + 1 > TABLE_SLOTS_MAX as usize {
            return Err(format!(
                "{} regions exceeds the {} a dispatch word holds",
                regions.len(),
                TABLE_SLOTS_MAX
            ));
        }
        let keep = if failed[region_idx] { 1 } else { region.blocks.len() };
        if keep > BLOCK_MASK as usize {
            return Err(format!("{keep} blocks in one region exceeds the {BLOCK_MASK} a dispatch word holds"));
        }
        for (block_idx, block) in region.blocks.iter().enumerate().take(keep) {
            if !slot_of(region, failed[region_idx], block_idx) {
                continue;
            }
            let key = block.addr >> 2;
            let mut slot = (key & mask as u64) as usize;
            loop {
                let at = slot * TABLE_SLOT as usize;
                let tag = u64::from_le_bytes(table[at + 8..at + 16].try_into().unwrap());
                if tag == 0 {
                    let payload = (((region_idx as u32) + 1) << BLOCK_BITS) | block_idx as u32;
                    table[at..at + 4].copy_from_slice(&payload.to_le_bytes());
                    // A slot that is not an entry point exists because code returns the pc.
                    table[at + SLOT_CATEGORY as usize] = *category
                        .get(&block.addr)
                        .unwrap_or(&CAT_RETURNED);
                    table[at + 8..at + 16].copy_from_slice(&(key + 1).to_le_bytes());
                    live += 1;
                    break;
                }
                // Two regions can hold the same start, when one reaches an address across its
                // bounds and another begins there: the entry stays one, and a region that
                // translates wins over one that could only trap.
                if tag == key + 1 {
                    let held = u32::from_le_bytes(table[at..at + 4].try_into().unwrap()) >> BLOCK_BITS;
                    let held = (held as usize).saturating_sub(1);
                    if failed.get(held) == Some(&true) && !failed[region_idx] {
                        let payload = (((region_idx as u32) + 1) << BLOCK_BITS) | block_idx as u32;
                        table[at..at + 4].copy_from_slice(&payload.to_le_bytes());
                    }
                    break;
                }
                slot = (slot + 1) & mask as usize;
            }
        }
    }
    // `blocks` counts what the regions hold, and two regions can hold the same start, so it is only
    // an upper bound: the table is narrowed to the width the entries actually in it need.
    let need = (live * 2).next_power_of_two().max(TABLE_MIN_SLOTS);
    if need < slots {
        let mask = (need - 1) as u32;
        let mut narrow = vec![0u8; (need * TABLE_SLOT) as usize];
        for at in (0..table.len()).step_by(TABLE_SLOT as usize) {
            let tag = u64::from_le_bytes(table[at + 8..at + 16].try_into().unwrap());
            if tag == 0 {
                continue;
            }
            let mut slot = ((tag - 1) & mask as u64) as usize;
            loop {
                let to = slot * TABLE_SLOT as usize;
                if u64::from_le_bytes(narrow[to + 8..to + 16].try_into().unwrap()) == 0 {
                    narrow[to..to + 8].copy_from_slice(&table[at..at + 8]);
                    narrow[to + 8..to + 16].copy_from_slice(&table[at + 8..at + 16]);
                    break;
                }
                slot = (slot + 1) & mask as usize;
            }
        }
        return Ok((narrow, mask, live));
    }
    Ok((table, mask, live))
}

/// One byte per 4 KiB page for the ranges this translator maps: engine memory, the images and the
/// stack. `mmap` and `mprotect` maintain the rest of it at run time.
fn page_table(images: &[&Elf], stack_floor: u64, stack_top: u64, chunks: u32) -> Vec<u8> {
    let mut ptes = vec![0u8; chunks as usize * PTE_PAGES as usize];
    let mut set = |lo: u64, hi: u64, bits: u8| {
        let lo_page = (lo >> 12) as usize;
        let hi_page = (((hi + 0xfff) >> 12) as usize).min(ptes.len());
        for p in lo_page..hi_page {
            ptes[p] |= bits;
        }
    };
    set(stack_floor, stack_top, pte::LOAD | pte::WRITABLE);
    for image in images {
        for s in &image.segments {
            let mut bits = pte::LOAD;
            if s.flags & PF_W != 0 {
                bits |= pte::WRITABLE;
            }
            if s.flags & crate::elf::PF_X != 0 {
                bits |= pte::EXECUTABLE | pte::TRANSLATED;
            }
            set(s.vaddr, s.end(), bits);
        }
    }
    ptes
}

/// Data segments for the nonzero runs of `bytes`, so a mostly-empty page table costs its entries
/// rather than its size: linear memory starts zeroed.
fn push_sparse(m: &mut Module, base: u64, bytes: &[u8]) {
    // A run reaches across a gap of zeros up to a page, so a segment is a page of an image rather
    // than a run of instructions: an engine holds a hundred thousand data segments and a program of
    // any size has more runs than that.
    const GAP: usize = 4096;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0 {
            i += 1;
            continue;
        }
        let start = i;
        let mut last = i;
        while i < bytes.len() {
            if bytes[i] != 0 {
                last = i;
            } else if i - last > GAP {
                break;
            }
            i += 1;
        }
        m.data.push((base + start as u64, bytes[start..=last].to_vec()));
    }
}

/// The images one process starts with: the program itself and, when it is dynamically linked, the
/// loader the kernel would have started instead. Both are translated into one module, because the
/// loader hands control to the program by jumping, not by `exec`.
pub struct Images<'a> {
    pub main: &'a Elf,
    pub interp: Option<&'a Elf>,
}

impl Images<'_> {
    fn all(&self) -> impl Iterator<Item = &Elf> {
        std::iter::once(self.main).chain(self.interp)
    }
}

/// Instruction words, and the addresses a region may start at, for a set of images.
///
/// The whole-image translator and the page translator that runs later both call this, so a page
/// translated on demand cannot disagree with what a single pass would have produced.
pub struct Site {
    pub insns: BTreeMap<u64, Insn>,
    pub entries: BTreeSet<u64>,
    pub pointer_entries: BTreeSet<u64>,
    /// Why each entry point is one, as a `CAT_*`, for the slot the table gives it: a slot's own word
    /// says where its pc came from, so a finished run can be read back as a census.
    pub category: BTreeMap<u64, u8>,
    /// Every address a branch or a call names, with the one instruction that names it, for the
    /// addresses only one instruction names. A callee nothing else reaches is inlined into its
    /// caller: with a single reference there is one copy of the code, no dispatch slot for the
    /// entry, and a `bl` that is a branch into the callee's first block.
    pub sole_ref: HashMap<u64, u64>,
    /// Addresses that stay regions of their own however few references they have.
    pub pinned: BTreeSet<u64>,
    /// The `br`s that read a jump table the image holds, by the pc of the `br`, with the code
    /// addresses the table names. A region takes those addresses in as blocks of its own, which is
    /// what puts a dispatch's handlers in the region that dispatches to them.
    pub dispatch: HashMap<u64, Vec<u64>>,
}

pub fn sites<'a>(images: &[&'a Elf]) -> Site {
    // Decode every image's instructions once, section by section: an executable segment also holds
    // read-only data, and a word of that is not an instruction. Literal pools and padding inside a
    // code section decode to Undefined, which is only an error if a translated block reaches it.
    let mut insns: BTreeMap<u64, Insn> = BTreeMap::new();
    for image in images {
        for (lo, hi) in image.instruction_ranges() {
            let mut a = lo;
            while a + 4 <= hi {
                let Some(w) = image.vaddr_bytes(a, 4) else { break };
                insns.insert(a, decode(u32::from_le_bytes(w.try_into().unwrap())));
                a += 4;
            }
        }
    }

    // Entry points: the ELF entries, every function symbol in executable code, every direct call
    // target. A branch to an entry starts a new region instead of being folded into this one.
    let mut entries: BTreeSet<u64> = BTreeSet::new();
    let mut category: BTreeMap<u64, u8> = BTreeMap::new();
    // The first source to name an address is the one it is recorded under, so the order here is the
    // order of trust: metadata, then the instruction stream, then the guesses.
    let note = |a: u64, c: u8, category: &mut BTreeMap<u64, u8>| {
        category.entry(a).or_insert(c);
    };
    for image in images {
        entries.insert(image.entry);
        note(image.entry, CAT_ELF, &mut category);
        for s in &image.symbols {
            if s.is_func && insns.contains_key(&s.value) {
                entries.insert(s.value);
                note(s.value, CAT_SYMBOL, &mut category);
            }
        }
    }
    for (&addr, i) in &insns {
        if let Insn::Bl { offset } = i {
            let t = (addr as i64 + *offset) as u64;
            if insns.contains_key(&t) {
                entries.insert(t);
                note(t, CAT_CALL, &mut category);
            }
        }
    }
    // Every function the unwind tables describe, which is the only complete list of entry points a
    // stripped image has.
    for image in images {
        for at in image.function_entries() {
            if insns.contains_key(&at) {
                entries.insert(at);
                note(at, CAT_UNWIND, &mut category);
            }
        }
    }

    // Addresses that only a value reaches: built by `adrp` + `add`, or stored in the image's data.
    // Either can land on a number that is not code, so a region that fails to translate there
    // becomes a trap rather than failing the image.
    let mut pointer_entries = pointer_entries(&insns);
    for &p in &pointer_entries {
        note(p, CAT_ADRP, &mut category);
    }

    // A function reached only through a pointer has no branch to discover it: the pointer is what
    // makes it an entry, so every code address an image stores in its writable data becomes one.
    // Read-only data is left out: an ELF header holds addresses by construction.
    for image in images {
        // The headers are mapped inside the first loadable segment, so their words are not pointers.
        let headers_end = image.phoff + image.phnum as u64 * image.phentsize as u64;
        for s in &image.segments {
            if s.flags & PF_X != 0 || s.filesz < 8 {
                continue;
            }
            let start = s.file_offset.max(headers_end) as usize;
            let end = (s.file_offset + s.filesz) as usize;
            let Some(bytes) = image.image.get(start..end) else { continue };
            for w in bytes.chunks_exact(8) {
                let word = u64::from_le_bytes(w.try_into().unwrap());
                // A null pointer is not a code address, and with a relocatable image it would
                // otherwise land on the image base, which is the ELF header.
                if word == 0 {
                    continue;
                }
                let v = word.wrapping_add(image.bias);
                if insns.contains_key(&v) {
                    pointer_entries.insert(v);
                    note(v, CAT_DATA, &mut category);
                }
            }
        }
    }
    let dispatch = dispatch_targets(&insns, images);
    Site {
        pinned: images.iter().map(|i| i.entry).collect(),
        sole_ref: sole_reference(&insns),
        dispatch,
        insns,
        entries,
        pointer_entries,
        category,
    }
}

/// The addresses exactly one branch or call names, with that instruction.
fn sole_reference(insns: &BTreeMap<u64, Insn>) -> HashMap<u64, u64> {
    let mut count: HashMap<u64, (u32, u64)> = HashMap::new();
    for (&addr, i) in insns {
        let target = match *i {
            Insn::B { offset }
            | Insn::Bl { offset }
            | Insn::BCond { offset, .. }
            | Insn::Cbz { offset, .. }
            | Insn::Tbz { offset, .. } => (addr as i64 + offset) as u64,
            _ => continue,
        };
        let e = count.entry(target).or_insert((0, addr));
        e.0 += 1;
        e.1 = addr;
    }
    count.into_iter().filter(|(_, v)| v.0 == 1).map(|(k, v)| (k, v.1)).collect()
}

/// Instruction words and the addresses a region may start at, for a page of code that has no file
/// behind it: a guest's own JIT wrote the bytes, so the bytes are the whole of what is known. A
/// branch out of the page reaches the dispatcher, which translates the page it lands in when the
/// run gets there.
pub fn sites_of_code(at: u64, bytes: &[u8]) -> Site {
    let page = at & !0xfff;
    let mut insns: BTreeMap<u64, Insn> = BTreeMap::new();
    let mut a = page;
    for w in bytes.chunks_exact(4) {
        insns.insert(a, decode(u32::from_le_bytes(w.try_into().unwrap())));
        a += 4;
    }
    // The only function starts a page of generated code has are the ones it calls: there are no
    // symbols, no unwind tables and no loader to say where a function begins.
    let mut entries: BTreeSet<u64> = BTreeSet::new();
    for (&addr, i) in &insns {
        if let Insn::Bl { offset } = i {
            let t = (addr as i64 + *offset) as u64;
            if insns.contains_key(&t) {
                entries.insert(t);
            }
        }
    }
    let pointer_entries = pointer_entries(&insns);
    Site {
        sole_ref: sole_reference(&insns),
        // A table in a page of generated code is a table the guest wrote, and a `br` through one is
        // a jump the guest makes as often as it likes: the dispatcher answers it for now.
        dispatch: HashMap::new(),
        pinned: BTreeSet::new(),
        insns,
        entries,
        pointer_entries,
        category: BTreeMap::new(),
    }
}

/// Addresses that only a value reaches: built by `adrp` + `add`, inside the same instruction words.
fn pointer_entries(insns: &BTreeMap<u64, Insn>) -> BTreeSet<u64> {
    let mut out: BTreeSet<u64> = BTreeSet::new();
    for (&addr, insn) in insns {
        let Insn::AddSubImm { sf: _, sub: false, setflags: false, shift, imm: add, rn, rd } = *insn
        else {
            continue;
        };
        if rn != rd {
            continue;
        }
        // The `adrp` that a following `add` completes need not be its immediate predecessor: the
        // compiler interleaves several pairs.
        let page = (1..=8u64).find_map(|k| match insns.get(&addr.checked_sub(4 * k)?) {
            Some(Insn::Adrp { rd: base, imm }) if *base == rn => Some((addr - 4 * k, *imm)),
            _ => None,
        });
        let Some((page_addr, page_imm)) = page else { continue };
        let target = ((page_addr & !0xfff) as i64
            + (page_imm << 12)
            + ((add as i64) << (12 * shift))) as u64;
        if insns.contains_key(&target) {
            out.insert(target);
        }
    }
    out
}

/// Whether an instruction can write the general register `r`.
///
/// A lookup in front of a `br` is only worth emitting when the value the `ldr` left in the register
/// is still the value the `br` names, and this is the question that decides it, for both the register
/// the `br` reads and the one the table is addressed from.
fn writes_gpr(insn: &Insn, r: u32) -> bool {
    match *insn {
        Insn::Adr { rd, .. }
        | Insn::Adrp { rd, .. }
        | Insn::AddSubImm { rd, .. }
        | Insn::LogicalImm { rd, .. }
        | Insn::MoveWide { rd, .. }
        | Insn::Bitfield { rd, .. }
        | Insn::Extract { rd, .. }
        | Insn::OneSource { rd, .. }
        | Insn::Div { rd, .. }
        | Insn::ShiftReg { rd, .. }
        | Insn::MaddMsub { rd, .. }
        | Insn::MulHigh { rd, .. }
        | Insn::AddSubReg { rd, .. }
        | Insn::AddSubExt { rd, .. }
        | Insn::AddSubCarry { rd, .. }
        | Insn::LogicalReg { rd, .. }
        | Insn::CondSelect { rd, .. }
        | Insn::MulLong { rd, .. }
        | Insn::MrsSys { rd, .. }
        | Insn::FpToGpr { rd, .. }
        | Insn::FpToGprFixed { rd, .. }
        | Insn::VecHighToGpr { rd, .. }
        | Insn::VecCopy { rd, .. } => rd == r,
        // A load's destination, and the base a pre- or post-index form writes back.
        Insn::LoadStore { is_load, mode, rt, rn, .. } => {
            (is_load && rt == r) || (mode != LsMode::Register && rn == r)
        }
        Insn::LoadStorePair { is_load, mode, rt, rt2, rn, .. } => {
            (is_load && (rt == r || rt2 == r)) || (mode != PairMode::Offset && rn == r)
        }
        Insn::Literal { rt, .. } => rt == r,
        // An exclusive load leaves what it read in the register; a store-and-op leaves the status
        // there, and `cas` puts the old value in either of its two operands.
        Insn::Atomic { is_load, rt, .. } => is_load && rt == r,
        Insn::AtomicCas { rt, rs, .. } => rt == r || rs == r,
        // A call leaves the return address, whichever register it then uses.
        Insn::Bl { .. } | Insn::Blr { .. } => r == 30,
        _ => false,
    }
}

/// The address a register holds from the `adrp` and `add`s that last wrote it before `at`.
///
/// A jump table is reached by `adrp x, <page>` and one or two `add`s, and none of them is
/// necessarily next to another or to the use: the compiler interleaves several pairs, hoists the
/// page out of the loop into a register of its own, and completes it where the table is read.
fn reg_address(insns: &BTreeMap<u64, Insn>, at: u64, reg: u32, depth: u32) -> Option<u64> {
    if depth == 0 {
        return None;
    }
    let mut off: u64 = 0;
    for k in 1..=32u64 {
        let p = at.checked_sub(4 * k)?;
        match insns.get(&p) {
            Some(&Insn::Adrp { rd, imm }) if rd == reg => {
                return Some((((p & !0xfff) as i64 + (imm << 12)) as u64).wrapping_add(off))
            }
            // `add x, x, #off` keeps the walk going: the page is further back.
            Some(&Insn::AddSubImm { sub: false, setflags: false, shift, imm, rn, rd, .. })
                if rd == reg =>
            {
                let add = imm << (12 * shift);
                if rn == reg {
                    off = off.wrapping_add(add);
                    continue;
                }
                let base = reg_address(insns, p, rn, depth - 1)?;
                return Some(base.wrapping_add(off).wrapping_add(add));
            }
            Some(i) if writes_gpr(i, reg) => return None,
            _ => {}
        }
    }
    None
}

/// The code addresses a jump table names, in order, stopping at the first word that is not one.
///
/// A table of handlers is dense: every entry past the last one is some other object, and a word of
/// data that happens to be a code address would pull code nothing dispatches to into a region.
fn table_entries(images: &[&Elf], insns: &BTreeMap<u64, Insn>, table: u64) -> Vec<u64> {
    // An entry past the last of a table this size is the padding of something else.
    const MOST: u64 = 1 << 12;
    for image in images {
        let mut out = Vec::new();
        for k in 0..MOST {
            let Some(bytes) = image.vaddr_bytes(table + 8 * k, 8) else { break };
            let word = u64::from_le_bytes(bytes.try_into().unwrap());
            let target = word.wrapping_add(image.bias);
            if !insns.contains_key(&target) {
                break;
            }
            out.push(target);
        }
        // One entry is a function pointer, which every indirect call already translates: a table is
        // what more than one target in one place is.
        if out.len() >= 2 {
            return out;
        }
    }
    Vec::new()
}

/// The computed-goto idiom: `ldr xN, [xT, xI, lsl #3]` and then `br xN`, where `xT` names a table of
/// code addresses the image itself holds. An interpreter's bytecode dispatch and a dense `switch`
/// both compile to it, and every step of one leaves the region to ask the dispatcher for a pc the
/// table already named.
fn dispatch_targets(insns: &BTreeMap<u64, Insn>, images: &[&Elf]) -> HashMap<u64, Vec<u64>> {
    let mut out: HashMap<u64, Vec<u64>> = HashMap::new();
    for (&pc, insn) in insns {
        let Insn::Br { rn } = *insn else { continue };
        // The load that fills the register, with nothing in between that could have overwritten it.
        let mut table: Option<u64> = None;
        for k in 1..=24u64 {
            let Some(&prev) = insns.get(&(pc - 4 * k)) else { break };
            match prev {
                Insn::LoadStore {
                    size: 3,
                    is_load: true,
                    mode: LsMode::Register,
                    offset: 0,
                    rn: base,
                    rt,
                    ..
                } if rt == rn => {
                    table = reg_address(insns, pc - 4 * k, base, 3);
                    break;
                }
                i if writes_gpr(&i, rn) => break,
                _ => {}
            }
        }
        let Some(table) = table else { continue };
        let targets = table_entries(images, insns, table);
        if !targets.is_empty() {
            out.insert(pc, targets);
        }
    }
    out
}

/// Every access shape, in the order `Access::index` numbers them.
const ACCESS_SHAPES: [Access; N_ACCESS] = [
    Access::Load8U,
    Access::Load16U,
    Access::Load32,
    Access::Load64,
    Access::Load8S64,
    Access::Load16S64,
    Access::Load32S64,
    Access::Load8S32,
    Access::Load16S32,
    Access::Store8,
    Access::Store16,
    Access::Store32,
    Access::Store64,
    Access::VLoad128,
    Access::VLoad64,
    Access::VLoad32,
    Access::VStore128,
    Access::VStore64,
    Access::VStore32,
    Access::VLoad8Splat,
    Access::VLoad16Splat,
    Access::VLoad32Splat,
    Access::VLoad64Splat,
];

/// One access to a page past the first memory, as a function of its own.
///
/// The chunk number the address carries picks the memory, and each arm of the jump table is the
/// same test the inline path makes: the page table covers every chunk, and an address indexes it
/// with `addr >> 12` because the bits above 32 are already that chunk's part of the table. An arm
/// the address space does not have traps, which is what an address past the end answers with a
/// single memory too.
/// A byte-at-a-time copy between the guest and the scratch, for an access that ends in the next
/// memory. Every byte picks its memory from the address it lands at, which is the same rule the
/// access itself follows, and a byte is the widest thing that cannot cross a boundary.
fn emit_straddle(m: &mut Module, ty: u32, to_scratch: bool, chunks: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.locals = vec![I32, I32]; // 2 = i, 3 = the chunk it lands in
    f.i32c(0);
    f.ls(2);
    f.block();
    f.loop_();
    // While there are bytes left.
    f.lg(2);
    f.lg(1);
    f.op(I32_GE_U);
    f.op(IF);
    f.body.push(0x40);
    f.br(2); // out of the block, past the loop
    f.end();
    f.lg(0);
    f.lg(2);
    f.op(I64_EXTEND_I32_U);
    f.op(I64_ADD);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.wrap_i64();
    f.ls(3);
    for chunk in 0..chunks {
        f.lg(3);
        f.i32c(chunk as i32);
        f.op(I32_EQ);
        f.op(IF);
        f.body.push(0x40);
        // The offset inside that chunk's memory.
        if to_scratch {
            // The scratch is where the byte goes, so its address is pushed first: a store takes the
            // value off the stack before the address.
            f.i32c(SCRATCH as i32);
            f.lg(2);
            f.op(I32_ADD);
            f.lg(0);
            f.lg(2);
            f.op(I64_EXTEND_I32_U);
            f.op(I64_ADD);
            f.wrap_i64();
            f.mem_at(chunk, I32_LOAD8_U, 0, 0);
            f.mem_at(0, I32_STORE8, 0, 0);
        } else {
            f.lg(0);
            f.lg(2);
            f.op(I64_EXTEND_I32_U);
            f.op(I64_ADD);
            f.wrap_i64();
            f.i32c(SCRATCH as i32);
            f.lg(2);
            f.op(I32_ADD);
            f.mem_at(0, I32_LOAD8_U, 0, 0);
            f.mem_at(chunk, I32_STORE8, 0, 0);
        }
        f.lg(2);
        f.i32c(1);
        f.op(I32_ADD);
        f.ls(2);
        f.br(1); // the next byte
        f.end();
    }
    // A chunk this machine does not have: an address past the space, which the caller's bound
    // already refused, so this is the same trap it would have taken.
    f.i32c(trap::RANGE);
    f.lg(0);
    f.lg(1);
    f.call(1);
    f.op(UNREACHABLE);
    f.end();
    f.end();
    id
}

/// The load or store an access shape is, in the memory `memory` at offset zero. The address and the
/// value are already on the stack.
fn storage(f: &mut Func, shape: &AccessShape, memory: u32) {
    if shape.vector {
        if shape.op == simd::V128_STORE64_LANE || shape.op == simd::V128_STORE32_LANE {
            f.simd_mem_lane_at(memory, shape.op, shape.align, 0, 0);
        } else {
            f.simd_mem_at(memory, shape.op, shape.align, 0);
        }
    } else {
        f.mem_at(memory, shape.op as u8, shape.align, 0);
    }
}

fn emit_chunk_access(
    m: &mut Module,
    ty: u32,
    shape: &AccessShape,
    plan: &Plan,
    into_scratch: u32,
    out_of_scratch: u32,
) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    // The parameters: the address, the value of a store, and the pc the trap reports.
    let (value, pc) = if shape.store { (1u32, 2u32) } else { (u32::MAX, 1u32) };

    let emit_trap = |f: &mut Func, kind: i32| {
        f.i32c(kind);
        f.lg(0);
        f.lg(pc);
        f.call(1);
        f.op(UNREACHABLE);
    };

    // The same 64-bit bound the inline path checks: an address the address space does not reach is
    // not a chunk of it.
    f.lg(0);
    f.i64c((plan.mem_size - shape.width) as i64);
    f.op(I64_GT_U);
    f.op(IF);
    f.body.push(0x40);
    emit_trap(f, trap::RANGE);
    f.end();

    // One block per chunk the address space has above the first, and one more for the default arm,
    // because a branch needs a label of its own to land on.
    for _ in 0..plan.chunks {
        f.block();
    }
    f.lg(0);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.wrap_i64();
    f.i32c(1);
    f.op(I32_SUB);
    let labels: Vec<u32> = (0..plan.chunks - 1).collect();
    f.br_table(&labels, plan.chunks - 1);

    for chunk in 1..plan.chunks {
        f.end();
        // The page's entry: the first byte of the access, and the byte after the last one when the
        // access does not stay inside a page. Both have to be mapped, and a store needs them
        // writable.
        let need = if shape.store { pte::STORE as i32 } else { pte::LOAD as i32 };
        // An access that stays inside one page costs one entry; one that does not is two, and the
        // answer is both of them, which is what the inline path does.
        let offsets: &[u64] = if shape.width > 1 { &[0, shape.width - 1] } else { &[0] };
        let mut first = true;
        for &off in offsets {
            f.lg(0);
            if off != 0 {
                f.i64c(off as i64);
                f.op(I64_ADD);
            }
            f.i64c(12);
            f.op(I64_SHR_U);
            f.wrap_i64();
            f.i32c(plan.pte_base as i32);
            f.op(I32_ADD);
            f.mem(I32_LOAD8_U, 0, 0);
            if !first {
                f.op(I32_AND);
            }
            first = false;
        }
        f.i32c(need);
        f.op(I32_AND);
        f.i32c(need);
        f.op(I32_NE);
        f.op(IF);
        f.body.push(0x40);
        emit_trap(f, if shape.store { trap::WRITE } else { trap::READ });
        f.end();

        // An address within one access of the end of this memory ends in the next one, and wasm
        // names one memory per instruction: the bytes go through the scratch a byte at a time, and
        // the access itself is the same instruction pointed at it.
        f.lg(0);
        f.i64c(0xffff_ffff);
        f.op(I64_AND);
        f.i64c(shape.width as i64);
        f.op(I64_ADD);
        f.i64c(1 << 32);
        f.op(I64_GT_U);
        f.op(IF);
        f.body.push(if shape.store { 0x40 } else { shape.value });
        if shape.store {
            f.i32c(SCRATCH as i32);
            f.lg(value);
            storage(f, shape, 0);
            f.lg(0);
            f.i32c(shape.width as i32);
            f.call(out_of_scratch);
        } else {
            f.lg(0);
            f.i32c(shape.width as i32);
            f.call(into_scratch);
            f.i32c(SCRATCH as i32);
            storage(f, shape, 0);
        }
        f.op(ELSE);
        f.lg(0);
        f.wrap_i64();
        if shape.store {
            f.lg(value);
        }
        storage(f, shape, chunk);
        f.end();
        f.ret();
    }
    // The default of the jump table: an address in a chunk this machine does not have.
    f.end();
    emit_trap(f, trap::RANGE);
    id
}

/// A fault the access function raises: the kind, the address, and a pc of zero, because the
/// function is shared by every site that names it and there is no one instruction to report.
fn access_trap(f: &mut Func, kind: i32, pc: Option<u32>) {
    f.i32c(kind);
    f.lg(0);
    match pc {
        Some(p) => {
            f.lg(p);
        }
        None => {
            f.i32c(0);
        }
    }
    f.call(1);
    f.op(UNREACHABLE);
}

/// The bound, the page's bits, and the access itself, against the first memory.
fn near_access(f: &mut Func, shape: &AccessShape, plan: &Plan, pc: Option<u32>) {
    let need = if shape.store { pte::STORE as i32 } else { pte::LOAD as i32 };
    f.lg(0);
    f.i64c((plan.mem_size - shape.width) as i64);
    f.op(I64_GT_U);
    f.op(IF);
    f.body.push(0x40);
    access_trap(f, trap::RANGE, pc);
    f.end();

    // The page of the first byte, and of the last one when the access does not stay inside a page.
    let offsets: &[u64] = if shape.width > 1 { &[0, shape.width - 1] } else { &[0] };
    let mut first = true;
    for &off in offsets {
        f.lg(0);
        if off != 0 {
            f.i64c(off as i64);
            f.op(I64_ADD);
        }
        f.wrap_i64();
        f.i32c(12);
        f.op(I32_SHR_U);
        f.i32c(plan.pte_base as i32);
        f.op(I32_ADD);
        f.mem(I32_LOAD8_U, 0, 0);
        if !first {
            f.op(I32_AND);
        }
        first = false;
    }
    f.i32c(need);
    f.op(I32_AND);
    f.i32c(need);
    f.op(I32_NE);
    f.op(IF);
    f.body.push(0x40);
    access_trap(f, if shape.store { trap::WRITE } else { trap::READ }, pc);
    f.end();

    f.lg(0);
    f.wrap_i64();
    if shape.store {
        f.lg(1);
    }
    f.mem_at(0, shape.op as u8, shape.align, 0);
}

/// One access to a guest page, as a function of its own: the address, and the value of a store.
/// An address space of more than one memory is answered here too, so the site that names this
/// function is a call whatever the address space is.
fn emit_access_fn(
    m: &mut Module,
    ty: u32,
    shape: &AccessShape,
    plan: &Plan,
    far: u32,
    fault_pc: bool,
) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    // The pc that a fault reports is the last parameter, which is the address the region was
    // translated for.
    let pc = if fault_pc { Some(if shape.store { 2 } else { 1 }) } else { None };
    if far != 0 {
        f.lg(0);
        f.i64c(32);
        f.op(I64_SHR_U);
        f.wrap_i64();
        f.op(I32_EQZ);
        f.op(IF);
        f.body.push(if shape.store { 0x40 } else { shape.value });
    }
    near_access(f, shape, plan, pc);
    if far != 0 {
        f.op(ELSE);
        f.lg(0);
        if shape.store {
            f.lg(1);
        }
        match pc {
            Some(p) => {
                f.lg(p);
            }
            None => {
                f.i32c(0);
            }
        }
        f.call(far);
        f.end();
    }
    id
}

/// Everything a module needs before its region bodies: the types, the two host imports and the
/// helpers the bodies call. A page translated later repeats this exactly, so a function emitted in
/// one module and a function emitted in the other see the same signatures and helper ids.
struct Prelude {
    ids: Ids,
    ty_region: u32,
}

fn prelude(m: &mut Module, cfg: &Config, plan: &Plan, import_helpers: bool) -> Prelude {
    // A region takes the block to start at and hands back the next pc. A page module imports the
    // image's register file rather than defining one, since the two instances have to name the
    // same registers for control to cross between them.
    if import_helpers {
        for r in 0..NR {
            m.global_imports.push(("env".into(), format!("x{r}"), I64, true));
        }
        for r in 0..NVEC {
            m.global_imports.push(("env".into(), format!("v{r}"), V128, true));
        }
    } else {
        m.globals.extend(std::iter::repeat((I64, true, 0)).take(NR as usize));
        m.globals.extend(std::iter::repeat((V128, true, 0)).take(NVEC as usize));
        for r in 0..NR {
            m.exports.push((format!("x{r}"), 3, G_X0 + r));
        }
        for r in 0..NVEC {
            m.exports.push((format!("v{r}"), 3, G_V0 + r));
        }
    }
    let ty_region = m.ty(vec![I32], vec![I64]);
    // The number is x8 cut to the 32 bits a syscall number fits in, so the host reads it as the
    // array index it is rather than converting an i64 per call.
    let ty_syscall = m.ty(vec![I32, I64, I64, I64, I64, I64, I64], vec![I64, I32]);
    let ty_trap = m.ty(vec![I32, I64, I32], vec![]);
    let ty_ii_i64 = m.ty(vec![I64, I64], vec![I64]);
    let ty_i_i64 = m.ty(vec![I64], vec![I64]);

    m.imports.push(Import { module: "env".into(), name: "syscall".into(), ty: ty_syscall });
    m.imports.push(Import { module: "env".into(), name: "trap".into(), ty: ty_trap });
    // `clock_gettime` reaches the host here rather than through the syscall path, which costs a
    // program with a clock in it two microseconds of every timeline: the id and the `timespec` in
    // the first chunk, and the answer is a kernel's errno.
    let ty_clock = m.ty(vec![I32, I32], vec![I32]);
    let clock = m.n_imports();
    m.imports.push(Import { module: "env".into(), name: "clock".into(), ty: ty_clock });
    m.globals.push((I32, true, 0));
    let ty_poll = m.ty(vec![], vec![I32]);
    let poll = m.n_imports();
    m.imports.push(Import { module: "env".into(), name: "poll".into(), ty: ty_poll });
    let poll_counter = m.global(I32, POLL_QUANTUM as i64);
    let trace_idx = if cfg.trace || cfg.trace_loops {
        let ty = m.ty(vec![I32, I64], vec![]);
        m.imports.push(Import { module: "env".into(), name: "trace2".into(), ty });
        Some(m.n_imports() - 1)
    } else {
        None
    };

    let mut chunks = [0u32; N_ACCESS];
    // A page translated while the guest runs takes the image's helpers: it is the same code, and
    // at sixty-four chunks the arms of the jump tables are two thirds of a page module. They are
    // imported here, before any function is defined, because an import comes first in the function
    // index space and `add_func` counts the imports that exist when it runs.
    if plan.chunks > 1 && import_helpers {
        for acc in ACCESS_SHAPES {
            let shape = acc.shape();
            let ty = if shape.store {
                m.ty(vec![I64, shape.value, I32], vec![])
            } else {
                m.ty(vec![I64, I32], vec![shape.value])
            };
            let index = m.n_imports();
            m.imports.push(Import { module: "env".into(), name: helper_name(acc), ty });
            chunks[acc.index()] = index;
        }
    }
    let umulh_id = emit_umulh(m, ty_ii_i64);
    let smulh_id = emit_smulh(m, ty_ii_i64, umulh_id);
    if plan.chunks > 1 && !import_helpers {
        let ty_copy = m.ty(vec![I64, I32], vec![]);
        let into_scratch = emit_straddle(m, ty_copy, true, plan.chunks);
        let out_of_scratch = emit_straddle(m, ty_copy, false, plan.chunks);
        for acc in ACCESS_SHAPES {
            let shape = acc.shape();
            let ty = if shape.store {
                m.ty(vec![I64, shape.value, I32], vec![])
            } else {
                m.ty(vec![I64, I32], vec![shape.value])
            };
            chunks[acc.index()] = emit_chunk_access(m, ty, &shape, plan, into_scratch, out_of_scratch);
        }
    }
    // A fault names the instruction that made it, which costs the site the immediate it takes to
    // say which one, so the argument is there only when the run is being debugged.
    let fault_pc = std::env::var_os("KOINEVM_FAULT_REPORTS").is_some();
    let mut access = [0u32; N_ACCESS];
    if !import_helpers {
        for acc in ACCESS_SHAPES {
            let shape = acc.shape();
            if shape.vector {
                continue;
            }
            let ty = if shape.store {
                let mut params = vec![I64, shape.value];
                if fault_pc {
                    params.push(I32);
                }
                m.ty(params, vec![])
            } else {
                let mut params = vec![I64];
                if fault_pc {
                    params.push(I32);
                }
                m.ty(params, vec![shape.value])
            };
            access[acc.index()] =
                emit_access_fn(m, ty, &shape, plan, chunks[acc.index()], fault_pc);
        }
    }
    let ids = Ids {
        syscall: 0,
        trap: 1,
        clock,
        trace: trace_idx,
        umulh: umulh_id,
        smulh: smulh_id,
        udiv: emit_udiv(m, ty_ii_i64),
        sdiv: emit_sdiv(m, ty_ii_i64),
        bswap64: emit_bswap(m, ty_i_i64, 64),
        bswap32: emit_bswap(m, ty_i_i64, 32),
        rbit64: emit_rbit(m, ty_i_i64),
        poll,
        poll_counter,
        ty_region,
        chunks,
        access,
        fault_pc,
    };
    Prelude { ids, ty_region }
}

/// Whether a module may take `[cell_base, map_top)` of the arena. The host moves the two cursors
/// towards each other and hands each translation the gap between them, so a request outside the
/// arena names a range that another module's cells or maps already hold.
fn check_arena(cell_base: u64, map_top: u64) -> Result<(), String> {
    if cell_base < LINK_BASE || cell_base > LINK_END || cell_base % 4 != 0 {
        return Err(format!("link-cell base 0x{cell_base:x} is outside the arena"));
    }
    if map_top > LINK_END || map_top % MAP_SLOT != 0 || map_top < cell_base {
        return Err(format!("map top 0x{map_top:x} is outside the arena above 0x{cell_base:x}"));
    }
    Ok(())
}

pub fn translate(
    images: Images,
    cfg: &Config,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    cell_base: u64,
    map_top: u64,
) -> Result<Output, String> {
    check_arena(cell_base, map_top)?;
    let elf = images.main;
    let ranges = elf.instruction_ranges();
    if ranges.is_empty() {
        return Err("no executable segment".into());
    }
    let code_lo = ranges.iter().map(|r| r.0).min().unwrap();
    let code_hi = ranges.iter().map(|r| r.1).max().unwrap();
    let plan = plan(cfg)?;
    let mem_size = plan.mem_size;
    let entry = images.interp.map(|i| i.entry).unwrap_or(elf.entry);

    let loaded: Vec<&Elf> = images.all().collect();

    let mut regions: Vec<Region> = Vec::new();
    let mut region_index: HashMap<u64, usize> = HashMap::new();
    // A lazy module emits no code, so it never needs the image decoded: decoding it here is the
    // cost the module exists to avoid, and the page requests pay it a page at a time instead.
    let mut stops: BTreeSet<u64> = BTreeSet::new();
    let mut category: BTreeMap<u64, u8> = BTreeMap::new();
    if !cfg.lazy {
        let Site {
            insns,
            entries,
            pointer_entries,
            category: cat,
            sole_ref,
            pinned,
            dispatch,
        } = sites(&loaded);
        category = cat;
        let mut queue: VecDeque<u64> = VecDeque::new();
        for &e in entries.iter().chain(pointer_entries.iter()) {
            queue.push_back(e);
        }
        stops = entries.union(&pointer_entries).copied().collect();
        let inline = Inliner {
            insns: &insns,
            sole_ref: &sole_ref,
            pointer_entries: &pointer_entries,
            pinned: &pinned,
        };
        let mut claimed: BTreeSet<u64> = BTreeSet::new();
        while let Some(start) = queue.pop_front() {
            if region_index.contains_key(&start) {
                continue;
            }
            let region =
                discover_region(start, &insns, &|pc| stops.contains(&pc), &claimed, &inline, &dispatch);
            if region.blocks.is_empty() {
                continue;
            }
            for chunk in split_region(region) {
                claimed.extend(chunk.blocks.iter().map(|b| b.addr));
                region_index.insert(chunk.blocks[0].addr, regions.len());
                regions.push(chunk);
            }
        }
        if !region_index.contains_key(&entry) {
            return Err(format!("entry point 0x{entry:x} did not decode"));
        }

        if regions.len() > TABLE_SLOTS_MAX as usize {
            return Err(format!("{} regions exceeds the dispatch table encoding", regions.len()));
        }
    }

    let (map_base, map_bytes) = allocate_maps(&mut regions, map_top);

    let stack_top = plan.stack_top;
    let stack_floor = plan.stack_floor;
    let heap_base = page_align(elf.image_end().max(IMAGE_BASE));
    if heap_base >= stack_floor {
        return Err("image too large for the fixed layout".into());
    }
    // A program that is not position-independent is linked where its toolchain put it, and Go links
    // at 64 KiB: the arena's floor is the program's own lowest segment when that is below the base
    // a PIE would be given. The engine keeps the first page of the first chunk, which holds the
    // register shadow, the trace ring and the scratch.
    let floor = if elf.etype == ET_EXEC {
        let low = elf.segments.iter().map(|s| s.vaddr).min().unwrap_or(IMAGE_BASE);
        (low & !0xfff).max(ENGINE_LOW)
    } else {
        IMAGE_BASE
    };
    for (image, arena) in images.all().zip([floor, INTERP_BASE]) {
        for s in &image.segments {
            if s.vaddr < arena || s.end() > stack_floor {
                return Err(format!(
                    "segment 0x{:x}..0x{:x} collides with engine memory, another image or the stack",
                    s.vaddr,
                    s.end()
                ));
            }
        }
    }
    if let Some(interp) = images.interp {
        let span = |e: &Elf| {
            (e.segments.iter().map(|s| s.vaddr).min().unwrap_or(0), e.image_end())
        };
        let (main_lo, main_hi) = span(elf);
        let (interp_lo, interp_hi) = span(interp);
        if main_lo < interp_hi && interp_lo < main_hi {
            return Err("the program and its loader overlap".into());
        }
    }

    let ptes = page_table(&loaded, stack_floor, stack_top, plan.chunks);

    // AT_BASE is the loader's load address, which after relocation is its own base.
    let interp_base = images.interp.map(|i| i.load_offset()).unwrap_or(0);
    let (stack_bytes, stack_used) =
        build_initial_stack(elf, interp_base, argv, envp, stack_top);
    let sp = stack_top - stack_used;

    let mut m = Module::new();
    // One memory per chunk of the guest's address space, and the first of them also holds the
    // engine's own state. A chunk is a whole 4 GiB except the last of a space that is not a
    // multiple of it, and the engine's memory is the first: the rest are always whole.
    m.mem_defs = (0..plan.chunks)
        .map(|k| if k == 0 { plan.chunk0_pages } else { CHUNK_PAGES })
        .collect();
    for k in 0..plan.chunks {
        m.exports.push(mem_export(k));
    }

    let Prelude { ids, ty_region } = prelude(&mut m, cfg, &plan, false);
    let ty_run = m.ty(vec![I64, I64, I32], vec![I32]);

    // The dispatch table is built from the emitted regions, so a region that had to become a trap
    // still holds the one slot its first block would have taken.
    let layout = Layout {
        bounds_check: cfg.bounds_check,
        trace: cfg.trace,
        trace_from: cfg.trace_from,
        trace_to: cfg.trace_to,
        allow_undefined: cfg.allow_undefined,
        track_slots: cfg.track_slots,
        mem_size,
        cell_base,
        map_top,
        chunks: plan.chunks,
        pte_base: plan.pte_base,
    };

    if std::env::var("KOINEVM_DUMP_REGIONS").is_ok() {
        for (i, r) in regions.iter().enumerate() {
            eprintln!("region {i} entry 0x{:x}", r.blocks[0].addr);
            for (bi, b) in r.blocks.iter().enumerate() {
                let end = b.insns.last().map(|x| x.0).unwrap_or(b.addr);
                eprintln!("  block {bi}: 0x{:x}..0x{:x} ({} insns)", b.addr, end, b.insns.len());
            }
        }
    }
    let mut instructions = 0usize;
    let mut unsupported: Vec<(u64, String)> = Vec::new();
    let (bodies, failed, handed, links, cells_used) = if cfg.lazy {
        (Vec::new(), Vec::new(), BTreeSet::new(), Vec::new(), 0)
    } else {
        emit_regions(&regions, &layout, &ids, ty_region, &mut unsupported, "module")
    };
    let mut region_func_ids = Vec::new();
    for (region, body) in regions.iter().zip(bodies) {
        instructions += region.blocks.iter().map(|b| b.insns.len()).sum::<usize>();
        let id = m.add_func(ty_region);
        *m.func_mut(id) = body;
        region_func_ids.push(id);
    }
    let run_id = m.add_func(ty_run);
    // A module exports the table it runs from, so there is always one, even when it holds no code
    // yet and the host grows it on the first miss.
    m.table_min = (region_func_ids.len() as u32).max(1);
    m.table_max = Some(TABLE_SLOTS_MAX);
    if !region_func_ids.is_empty() {
        m.elems.push((0, region_func_ids.clone()));
    }
    let (table_bytes, table_mask, table_live) =
        build_dispatch_table(&regions, &failed, &handed, &stops, &category)?;
    *m.func_mut(run_id) = emit_run(&ids, &layout, ty_run);
    // The arena the lookup reads: where the table is and how wide, and then the table itself.
    let mut at: Vec<u8> = Vec::with_capacity(8);
    at.extend_from_slice(&(TABLE_BASE as u32).to_le_bytes());
    at.extend_from_slice(&table_mask.to_le_bytes());
    m.data.push((TABLE_AT, at));

    for image in images.all() {
        for s in &image.segments {
            let bytes =
                image.image[s.file_offset as usize..(s.file_offset + s.filesz) as usize].to_vec();
            m.data.push((s.vaddr, bytes));
        }
    }
    push_sparse(&mut m, TABLE_BASE, &table_bytes);
    push_sparse(&mut m, plan.pte_base, &ptes);
    push_sparse(&mut m, map_base, &map_bytes);
    if !stack_bytes.is_empty() {
        m.data.push((sp, stack_bytes));
    }

    m.exports.push(("run".into(), 0, run_id));
    m.exports.push(("tbl".into(), 1, 0));
    // What a page translated at run time calls, so that it carries no helpers of its own.
    if plan.chunks > 1 {
        for acc in ACCESS_SHAPES {
            m.exports.push((helper_name(acc), 0, ids.chunks[acc.index()]));
        }
    }

    let wasm = m.encode();
    unsupported.sort();
    let mut pages: Vec<u64> = regions
        .iter()
        .flat_map(|r| r.blocks.iter().map(|b| b.addr & !0xfff))
        .collect();
    pages.sort_unstable();
    pages.dedup();
    Ok(Output {
        pages,
        cells: cells_used as u64 * 4,
        links,
        entry,
        sp,
        mem_pages: cfg.mem_pages,
        stats: Stats {
            instructions,
            regions: regions.len(),
            wasm_bytes: wasm.len(),
            guest_bytes: elf.image.len() + images.interp.map(|i| i.image.len()).unwrap_or(0),
        },
        interp_base,
        code_lo,
        code_hi,
        maps: map_bytes.len() as u64,
        unsupported,
        wasm,
        chunks: plan.chunks,
        map: MapInfo {
            pte_base: plan.pte_base,
            table_base: TABLE_BASE,
            table_mask,
            table_live,
            heap_base,
            // The heap grows up from the images and stops at whichever fixed thing is above it:
            // the loader when there is one, and never the dispatch arena.
            heap_limit: if images.interp.is_some() { INTERP_BASE } else { MMAP_BASE.min(TABLE_BASE) },
            mmap_base: MMAP_BASE,
            stack_floor,
            stack_top,
        },
    })
}

#[derive(Clone, Copy)]
struct Layout {
    bounds_check: bool,
    trace: bool,
    trace_from: u64,
    trace_to: u64,
    allow_undefined: bool,
    track_slots: bool,
    mem_size: u64,
    cell_base: u64,
    /// Where the maps of a later module start, which is the ceiling the cells of this one may not
    /// pass: the host moves it down by what each translation's maps took.
    map_top: u64,
    /// How many 4 GiB memories the guest's address space is carved into: one means every access is
    /// inline, and more mean the ones above the first go through a helper.
    chunks: u32,
    pte_base: u64,
}

struct Ids {
    syscall: u32,
    trap: u32,
    /// `clock_gettime`, which a program with a clock in it calls millions of times.
    clock: u32,
    /// Present only with --trace; called before every guest instruction.
    trace: Option<u32>,
    umulh: u32,
    smulh: u32,
    udiv: u32,
    sdiv: u32,
    bswap64: u32,
    bswap32: u32,
    rbit64: u32,
    /// The host's preemption point, called from a backward branch when the counter runs out.
    poll: u32,
    /// The counter itself, a mutable global so a loop iteration costs a decrement rather than a
    /// memory round trip. It starts and refills at the quantum.
    poll_counter: u32,
    ty_region: u32,
    /// One function per access shape, for the addresses past the first memory.
    chunks: [u32; N_ACCESS],
    /// One function per scalar access shape, doing the bounds and page tests and the access. Zero
    /// where a region carries the sequence itself: a page translated at run time, and the vector
    /// forms.
    access: [u32; N_ACCESS],
    /// Whether an access function takes the pc of the instruction that calls it, so a fault names
    /// it. `KOINEVM_FAULT_REPORTS=1`, off by default.
    fault_pc: bool,
}

/// Every access a guest makes, as the shape the helper for it is emitted from: wasm names the
/// memory in the instruction, so the one thing a helper does that the inline path does not is pick
/// the memory the chunk number names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Load8U,
    Load16U,
    Load32,
    Load64,
    Load8S64,
    Load16S64,
    Load32S64,
    Load8S32,
    Load16S32,
    Store8,
    Store16,
    Store32,
    Store64,
    VLoad128,
    VLoad64,
    VLoad32,
    VStore128,
    VStore64,
    VStore32,
    VLoad8Splat,
    VLoad16Splat,
    VLoad32Splat,
    VLoad64Splat,
}

const N_ACCESS: usize = 23;

/// The value a store carries, as the place it can be read from inside a branch.
#[derive(Clone, Copy)]
enum StoreValue {
    Gpr(u32, bool),
    Vec(u32),
    /// A lane of a vector register, extracted as the scalar a narrow store writes.
    Lane(u32, u32, u8),
}

struct AccessShape {
    /// The wasm operator, which the scalar group numbers in a byte and SIMD in a word.
    op: u32,
    align: u32,
    width: u64,
    /// The wasm type the access carries: a load's result, or a store's value.
    value: u8,
    store: bool,
    vector: bool,
}

/// The name a chunk helper is exported by the image and imported by a page translated later, so
/// that no page module carries a copy of every arm.
fn helper_name(acc: Access) -> String {
    format!("chunk{}", acc.index())
}

impl Access {
    fn index(self) -> usize {
        match self {
            Access::Load8U => 0,
            Access::Load16U => 1,
            Access::Load32 => 2,
            Access::Load64 => 3,
            Access::Load8S64 => 4,
            Access::Load16S64 => 5,
            Access::Load32S64 => 6,
            Access::Load8S32 => 7,
            Access::Load16S32 => 8,
            Access::Store8 => 9,
            Access::Store16 => 10,
            Access::Store32 => 11,
            Access::Store64 => 12,
            Access::VLoad128 => 13,
            Access::VLoad64 => 14,
            Access::VLoad32 => 15,
            Access::VStore128 => 16,
            Access::VStore64 => 17,
            Access::VStore32 => 18,
            Access::VLoad8Splat => 19,
            Access::VLoad16Splat => 20,
            Access::VLoad32Splat => 21,
            Access::VLoad64Splat => 22,
        }
    }

    fn shape(self) -> AccessShape {
        let scalar = |op, align, width, value, store| AccessShape {
            op,
            align,
            width,
            value,
            store,
            vector: false,
        };
        let vector = |op, align, width, store| AccessShape {
            op,
            align,
            width,
            value: V128,
            store,
            vector: true,
        };
        match self {
            Access::Load8U => scalar(I32_LOAD8_U as u32, 0, 1, I32, false),
            Access::Load16U => scalar(I32_LOAD16_U as u32, 1, 2, I32, false),
            Access::Load32 => scalar(I32_LOAD as u32, 2, 4, I32, false),
            Access::Load64 => scalar(I64_LOAD as u32, 3, 8, I64, false),
            Access::Load8S64 => scalar(I64_LOAD8_S as u32, 0, 1, I64, false),
            Access::Load16S64 => scalar(I64_LOAD16_S as u32, 1, 2, I64, false),
            Access::Load32S64 => scalar(I64_LOAD32_S as u32, 2, 4, I64, false),
            Access::Load8S32 => scalar(I32_LOAD8_S as u32, 0, 1, I32, false),
            Access::Load16S32 => scalar(I32_LOAD16_S as u32, 1, 2, I32, false),
            Access::Store8 => scalar(I32_STORE8 as u32, 0, 1, I32, true),
            Access::Store16 => scalar(I32_STORE16 as u32, 1, 2, I32, true),
            Access::Store32 => scalar(I32_STORE as u32, 2, 4, I32, true),
            Access::Store64 => scalar(I64_STORE as u32, 3, 8, I64, true),
            Access::VLoad128 => vector(simd::V128_LOAD, 4, 16, false),
            Access::VLoad64 => vector(simd::V128_LOAD64_ZERO, 3, 8, false),
            Access::VLoad32 => vector(simd::V128_LOAD32_ZERO, 2, 4, false),
            Access::VStore128 => vector(simd::V128_STORE, 4, 16, true),
            Access::VStore64 => vector(simd::V128_STORE64_LANE, 3, 8, true),
            Access::VStore32 => vector(simd::V128_STORE32_LANE, 2, 4, true),
            Access::VLoad8Splat => vector(simd::V128_LOAD8_SPLAT, 0, 1, false),
            Access::VLoad16Splat => vector(simd::V128_LOAD16_SPLAT, 1, 2, false),
            Access::VLoad32Splat => vector(simd::V128_LOAD32_SPLAT, 2, 4, false),
            Access::VLoad64Splat => vector(simd::V128_LOAD64_SPLAT, 3, 8, false),
        }
    }
}

/// How many backward branches a region runs before it asks the host whether to give up the CPU. A
/// loop iteration is a few nanoseconds, so this is a fraction of a millisecond: long enough that the
/// poll is not a measurable share of the loop, short enough that a signal or another thread is not
/// left waiting on a guest that is busy.
const POLL_QUANTUM: i32 = 1 << 16;

/// How many accesses a region needs before proving its frame pays: the entry pays one more page
/// table load and one more compare, and the region's own code is what it saves.
const FRAME_PROOF_ACCESSES: usize = 3;

/// The offset and width of an access whose address is the stack pointer plus a constant, which is
/// the shape a frame has.
fn frame_access(i: &Insn) -> Option<(i64, u64)> {
    match *i {
        Insn::LoadStore { mode, offset, rn: 31, size, .. } => match mode {
            LsMode::Unsigned | LsMode::Unscaled | LsMode::PreIndex => Some((offset, 1u64 << size)),
            LsMode::PostIndex => Some((0, 1u64 << size)),
            LsMode::Register => None,
        },
        Insn::LoadStorePair { mode, offset, rn: 31, width, .. } => match mode {
            PairMode::Offset | PairMode::PreIndex => Some((offset, 2 * (width as u64 / 8))),
            PairMode::PostIndex => Some((0, 2 * (width as u64 / 8))),
        },
        _ => None,
    }
}

/// Whether the frame covers `[off, off + width)`: an access the entry guard's two pages hold is one
/// inside the stack pointer's own page or the one below it, so it cannot be above the entry `sp`.
fn covered(delta: i64, off: i64, width: u64) -> bool {
    let lo = delta + off;
    let hi = lo + width as i64;
    lo >= -4096 && hi <= 1
}

/// How many guest blocks one emitted function may hold. The body of a region nests one wasm block
/// per guest block for its jump table, and the engine's bookkeeping for a function grows with the
/// square of that: `cc1` has a region of 48 thousand blocks whose wasm function V8 refuses to
/// compile at all. A chunk of a few hundred blocks is emitted as a region of its own, and the
/// dispatcher hands over at the boundary like it does at any other.
const REGION_BLOCKS_MAX: usize = 512;

/// One discovered region, as the pieces it is emitted from: a piece that begins at a block start is
/// a region, because that is what the dispatcher can be given.
fn split_region(region: Region) -> Vec<Region> {
    if region.blocks.len() <= REGION_BLOCKS_MAX {
        return vec![region];
    }
    let mut chunks = Vec::new();
    let mut blocks = region.blocks;
    while !blocks.is_empty() {
        let take = REGION_BLOCKS_MAX.min(blocks.len());
        let rest = blocks.split_off(take);
        let index_of = blocks.iter().enumerate().map(|(i, b)| (b.addr, i)).collect();
        chunks.push(Region { blocks, index_of, maps: HashMap::new() });
        blocks = rest;
    }
    chunks
}

/// What a region may take into itself: a callee that exactly one instruction reaches, and that is
/// not an address the program has any other way to reach.
pub struct Inliner<'a> {
    pub insns: &'a BTreeMap<u64, Insn>,
    pub sole_ref: &'a HashMap<u64, u64>,
    pub pointer_entries: &'a BTreeSet<u64>,
    pub pinned: &'a BTreeSet<u64>,
}

/// How many guest instructions of a callee a region may take into itself. A call to a helper of a
/// few instructions pays the region exit and the dispatcher's lookup on every call, and the jump it
/// becomes costs a fraction of that; a call to a function of a page's worth of code does not, and
/// the region around it pays for the code it now holds, in what the engine compiles and in where the
/// hot blocks end up.
const INLINE_INSNS_MAX: usize = 64;

impl Inliner<'_> {
    fn can(&self, site: u64, target: u64) -> bool {
        // One reference means one copy of the callee: no second region needs it, and no dispatch
        // slot has to name the entry it no longer has. A callee the program reaches through a value
        // keeps its own region, because nothing in the instruction stream says where the calls are.
        self.sole_ref.get(&target) == Some(&site)
            && self.insns.contains_key(&target)
            && !self.pointer_entries.contains(&target)
            && !self.pinned.contains(&target)
            && self.small_enough(target)
    }

    fn small_enough(&self, entry: u64) -> bool {
        let mut seen: Vec<u64> = Vec::new();
        let mut work = vec![entry];
        let mut count = 0usize;
        while let Some(start) = work.pop() {
            if seen.contains(&start) {
                continue;
            }
            seen.push(start);
            let mut a = start;
            loop {
                let Some(&ins) = self.insns.get(&a) else { break };
                count += 1;
                if count > INLINE_INSNS_MAX {
                    return false;
                }
                a += 4;
                match ins {
                    Insn::B { offset } => {
                        work.push(((a - 4) as i64 + offset) as u64);
                        break;
                    }
                    Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } | Insn::Tbz { offset, .. } => {
                        work.push(((a - 4) as i64 + offset) as u64);
                        work.push(a);
                        break;
                    }
                    Insn::Br { .. } | Insn::Ret { .. } => break,
                    _ if is_terminator(&ins) => {
                        work.push(a);
                        break;
                    }
                    _ => {}
                }
            }
        }
        true
    }
}

/// How wide one slot of a dispatch map is, and how few a map ever has: the key of the pc, and the
/// block of this region the key names. A key of zero is an empty slot, which no pc can be.
///
/// The key is `pc >> 2` in a word, because the two bits an instruction address never sets are the
/// only thing the shift costs: a word holds every pc of the first four chunks, and a pc above them
/// misses the map and reaches the dispatcher, which is where it went before there was one.
const MAP_SLOT: u64 = 8;
/// `MAP_SLOT` as the shift the lookup scales its slot by.
const MAP_SHIFT: u32 = 3;
const MAP_MIN_SLOTS: u64 = 8;
/// The most a module's maps may take of the arena. A region whose map did not fit loses its lookup
/// and keeps the dispatcher, which is what it had before.
const MAP_BYTES_MAX: u64 = 4 << 20;

/// The bytes the dispatch maps of these regions take, where each one goes, and the blob to push
/// there.
///
/// A map holds the pc of every block of its region, and every `br` of that region reads it, so one
/// copy per region answers a program's whole dispatch: an interpreter's two hundred and thirty
/// sites all read the one table, and the map of the region that took the handlers in decides where
/// each of them goes.
///
/// The maps grow down from `map_top` while the link cells grow up from the bottom of the arena: the
/// host moves the two cursors towards each other, so a module never takes a range whose cells or
/// maps another module holds, and the arena is spent when the two meet.
fn allocate_maps(regions: &mut [Region], map_top: u64) -> (u64, Vec<u8>) {
    // One map per region, keyed on every block start it holds: an interpreter's computed goto lands
    // on one of a few hundred handlers, all of them blocks of the one region that took them in, and
    // the map answers every dispatch site of that region with the single copy.
    let mut groups: Vec<(usize, Vec<u64>, Vec<u64>)> = Vec::new();
    for (i, region) in regions.iter().enumerate() {
        // A branch whose value is a block of its own region is the only thing this answers, and a
        // region with one block has none.
        if region.blocks.len() < 2 {
            continue;
        }
        let brs: Vec<u64> = region
            .blocks
            .iter()
            .flat_map(|b| b.insns.iter())
            .filter(|(_, insn)| matches!(insn, Insn::Br { .. }))
            .map(|(pc, _)| *pc)
            .collect();
        if brs.is_empty() {
            continue;
        }
        let keys: Vec<u64> = region.blocks.iter().map(|b| b.addr).collect();
        groups.push((i, brs, keys));
    }
    // Three slots for every two keys: linear probing has to meet an empty slot, and the power of two
    // that rounds it up leaves a probe of a step or two while a map holds most of a page's blocks.
    let slots_of =
        |count: usize| (count as u64 * 3 / 2 + 1).next_power_of_two().max(MAP_MIN_SLOTS);
    let bytes_of = |ts: &Vec<u64>| slots_of(ts.len()) * MAP_SLOT;
    let mut keep = groups.len();
    let mut total: u64 = groups.iter().map(|(_, _, ts)| bytes_of(ts)).sum();
    while total > MAP_BYTES_MAX && keep > 0 {
        keep -= 1;
        total -= bytes_of(&groups[keep].2);
    }
    groups.truncate(keep);
    let Some(top) = map_top.checked_sub(total).filter(|&t| t >= LINK_BASE) else {
        return (0, Vec::new());
    };
    let mut blob = vec![0u8; total as usize];
    let mut at = top;
    let mut off = 0usize;
    for (i, pcs, ts) in groups {
        let slots = slots_of(ts.len());
        let mask = (slots - 1) as u32;
        for pc in pcs {
            regions[i].maps.insert(pc, (at, mask));
        }
        for t in &ts {
            let key = (*t >> 2) as u32;
            let mut slot = (key & mask) as usize;
            loop {
                let o = off + slot * MAP_SLOT as usize;
                if blob[o..o + 4] == [0u8; 4] {
                    blob[o..o + 4].copy_from_slice(&key.to_le_bytes());
                    let block = regions[i].index_of[t] as u32;
                    blob[o + 4..o + 8].copy_from_slice(&block.to_le_bytes());
                    break;
                }
                slot = (slot + 1) & mask as usize;
            }
        }
        at += slots * MAP_SLOT;
        off += (slots * MAP_SLOT) as usize;
    }
    (top, blob)
}

/// How many guest instructions of jump-table targets a region may take into itself.
///
/// A site's table can name an interpreter's whole opcode set, and the code of one handler reaches
/// the next table: absorbing them transitively puts an image in one page's translation, and an
/// image the size of a language runtime then costs minutes to translate, for a fast path a fraction
/// of the blocks were going to get anyway. Past the budget the rest of the targets stay regions of
/// their own, and the lookup falls back to the dispatcher for the values it does not hold.
const DISPATCH_INSNS_MAX: usize = 2048;

fn discover_region(
    entry: u64,
    insns: &BTreeMap<u64, Insn>,
    is_stop: &dyn Fn(u64) -> bool,
    claimed: &BTreeSet<u64>,
    inline: &Inliner,
    dispatch: &HashMap<u64, Vec<u64>>,
) -> Region {
    // Pass 1: find every block start. A block runs from its start to the first terminator, which
    // may pass over a later block's start; that is fine here because only terminators and their
    // targets matter. Pass 2 slices the blocks so that they are disjoint.
    let mut starts: BTreeSet<u64> = BTreeSet::new();
    // The return pc of the inlined callee each start is the body of, so a `ret` there knows where it
    // goes without asking the dispatcher.
    let mut ret_of: HashMap<u64, u64> = HashMap::new();
    let mut worklist: Vec<(u64, Option<u64>)> = vec![(entry, None)];
    // What a jump table has taken of the budget, and which starts came from one.
    let mut absorbed = 0usize;
    let mut from_table: BTreeSet<u64> = BTreeSet::new();
    while let Some((start, ret)) = worklist.pop() {
        if !starts.insert(start) {
            continue;
        }
        if start % 4 != 0 || !insns.contains_key(&start) {
            starts.remove(&start);
            continue;
        }
        if let Some(pc) = ret {
            ret_of.insert(start, pc);
        }
        let mut a = start;
        loop {
            let Some(&ins) = insns.get(&a) else { break };
            if from_table.contains(&start) {
                absorbed += 1;
            }
            let here = a;
            a += 4;
            if !is_terminator(&ins) {
                continue;
            }
            let mut succ: Vec<(u64, Option<u64>)> = Vec::new();
            match ins {
                Insn::B { offset } => succ.push(((here as i64 + offset) as u64, ret)),
                Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } | Insn::Tbz { offset, .. } => {
                    succ.push(((here as i64 + offset) as u64, ret));
                    if insns.contains_key(&a) {
                        succ.push((a, ret));
                    }
                }
                // blr is a call: its return address is the fallthrough, exactly like bl.
                Insn::Ret { .. } => {}
                // A `br` through a jump table the image holds names its targets: they are blocks of
                // this region, so the step that follows is a branch inside wasm rather than a round
                // trip through the dispatcher. A target another region already holds stays there,
                // and the lookup falls back to the dispatcher for that value.
                Insn::Br { .. } => {
                    if absorbed <= DISPATCH_INSNS_MAX {
                        for t in dispatch.get(&here).into_iter().flatten() {
                            if insns.contains_key(t) && !claimed.contains(t) && !starts.contains(t) {
                                from_table.insert(*t);
                                worklist.push((*t, ret));
                            }
                        }
                    }
                }
                Insn::Bl { offset } => {
                    if insns.contains_key(&a) {
                        succ.push((a, ret));
                    }
                    let t = (here as i64 + offset) as u64;
                    // A call to this region's own entry is a recursion the return stack cannot hold
                    // as a branch, so it stays a call.
                    if t != entry && !claimed.contains(&t) && inline.can(here, t) {
                        succ.push((t, Some(here + 4)));
                    }
                }
                _ => {
                    if insns.contains_key(&a) {
                        succ.push((a, ret));
                    }
                }
            }
            for (s, c) in succ {
                // A callee's entry is a stop - the call names it - and is entered all the same.
                if (!is_stop(s) || s == entry || c.is_some())
                    && !claimed.contains(&s)
                    && !starts.contains(&s)
                {
                    worklist.push((s, c));
                }
            }
            break;
        }
    }

    // Pass 2: slice, stopping at any other block start or region entry, so no instruction is
    // emitted twice and every fallthrough lands on a real block boundary.
    let mut blocks: Vec<Block> = Vec::new();
    for &start in &starts {
        // A block another region already holds is reached through the dispatcher, not copied.
        if claimed.contains(&start) {
            continue;
        }
        let mut list = Vec::new();
        let mut a = start;
        loop {
            if a != start && (starts.contains(&a) || is_stop(a) || claimed.contains(&a)) {
                break;
            }
            let Some(&ins) = insns.get(&a) else { break };
            list.push((a, ins));
            a += 4;
            if is_terminator(&ins) {
                break;
            }
        }
        if !list.is_empty() {
            blocks.push(Block { addr: start, insns: list, ret: ret_of.get(&start).copied() });
        }
    }
    blocks.sort_by_key(|b| b.addr);
    if let Some(pos) = blocks.iter().position(|b| b.addr == entry) {
        let b = blocks.remove(pos);
        blocks.insert(0, b);
    }
    let index_of = blocks.iter().enumerate().map(|(i, b)| (b.addr, i)).collect();
    Region { blocks, index_of, maps: HashMap::new() }
}

// ---------------------------------------------------------------- initial stack

struct StackBuilder {
    cur: u64,
    chunks: Vec<(u64, Vec<u8>)>,
}

impl StackBuilder {
    fn bytes(&mut self, b: &[u8]) -> u64 {
        self.cur -= b.len() as u64;
        self.chunks.push((self.cur, b.to_vec()));
        self.cur
    }
    fn u64(&mut self, v: u64) -> u64 {
        self.bytes(&v.to_le_bytes())
    }
    fn align16(&mut self) {
        self.cur &= !0xf;
    }
}

/// A NUL-terminated copy of a string argument, which is what the stack holds.
fn cstr(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(0);
    out
}

pub fn build_initial_stack(
    elf: &Elf,
    interp_base: u64,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    stack_top: u64,
) -> (Vec<u8>, u64) {
    let mut sb = StackBuilder { cur: stack_top, chunks: Vec::new() };

    // The strings are bytes, not text: `execve` passes whatever the program gave it.
    let default: Vec<Vec<u8>> = vec![b"guest".to_vec()];
    let argv = if argv.is_empty() { &default } else { argv };

    let execfn_addr = sb.bytes(&cstr(&argv[0]));
    // The strings go down, and the kernel copies each group from its last entry to its first, so
    // ascending memory holds `argv[0]..argv[n], envp[0]..envp[m]` and not the reverse. A program
    // reads the gap between two neighbours as the size of the block: libuv takes the whole argv
    // area as `end of the last argv string - argv[0]`, and a reversed block answers that with a
    // negative length.
    let mut env_addrs = vec![0u64; envp.len()];
    for (i, e) in envp.iter().enumerate().rev() {
        env_addrs[i] = sb.bytes(&cstr(e));
    }
    let mut argv_addrs = vec![0u64; argv.len()];
    for (i, a) in argv.iter().enumerate().rev() {
        argv_addrs[i] = sb.bytes(&cstr(a));
    }
    let platform_addr = sb.bytes(b"aarch64\0");
    // A placeholder: the host fills these 16 bytes with fresh ones before it starts the guest,
    // because a translation is cached and a run is not.
    let random_addr = sb.bytes(&[
        0x4a, 0x9f, 0x11, 0x2c, 0x77, 0x03, 0xd5, 0x6e, 0x21, 0xb8, 0x64, 0x9a, 0x0f, 0x33, 0xc7, 0x58,
    ]);

    let phdr = elf
        .segments
        .iter()
        .filter(|s| elf.phoff >= s.file_offset && elf.phoff < s.file_offset + s.filesz)
        .map(|s| s.vaddr + (elf.phoff - s.file_offset))
        .next();

    let mut auxv: Vec<(u64, u64)> = Vec::new();
    if let Some(p) = phdr {
        auxv.push((3, p));
    }
    auxv.push((4, elf.phentsize as u64));
    auxv.push((5, elf.phnum as u64));
    auxv.push((6, 4096));
    // AT_BASE is the loader's load address, and the only auxv entry about the loader: AT_ENTRY and
    // AT_PHDR describe the program itself, which is how the loader finds what it was started for.
    if interp_base != 0 {
        auxv.push((7, interp_base));
    }
    auxv.push((8, 0));
    auxv.push((9, elf.entry));
    auxv.push((11, 0));
    auxv.push((12, 0));
    auxv.push((13, 0));
    auxv.push((14, 0));
    auxv.push((15, platform_addr));
    // AT_HWCAP stays 0, which puts glibc on its baseline routines. The ones it would pick for a CPU
    // with FP and ASIMD are hand-written assembly - the string, memory and crypto paths - and that is
    // the instruction coverage that has been checked least; a refusal there kills the run.
    auxv.push((16, 0));
    auxv.push((17, 100));
    auxv.push((23, 0));
    auxv.push((25, random_addr));
    auxv.push((26, 0));
    auxv.push((31, execfn_addr));

    let slots = 1 + (argv_addrs.len() + 1) + (env_addrs.len() + 1) + (auxv.len() * 2 + 2);
    sb.align16();
    // `argc` is the lowest word, so the entry point sees a 16-byte aligned stack only if the
    // words below it come to an even count, which is what the ABI expects at a function entry.
    if slots % 2 == 1 {
        sb.cur -= 8;
    }

    // AT_NULL is a pair like every other entry.
    sb.u64(0);
    sb.u64(0);
    for (t, v) in auxv.iter().rev() {
        sb.u64(*v);
        sb.u64(*t);
    }
    sb.u64(0);
    for a in env_addrs.iter().rev() {
        sb.u64(*a);
    }
    sb.u64(0);
    for a in argv_addrs.iter().rev() {
        sb.u64(*a);
    }
    let sp = sb.u64(argv_addrs.len() as u64);

    let mut blob = vec![0u8; (stack_top - sp) as usize];
    for (addr, bytes) in &sb.chunks {
        let off = (addr - sp) as usize;
        blob[off..off + bytes.len()].copy_from_slice(bytes);
    }
    (blob, stack_top - sp)
}

// ---------------------------------------------------------------- numeric helpers

fn emit_umulh(m: &mut Module, ty: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.locals = vec![I64; 9]; // 2..10
    let (alo, ahi, blo, bhi, p0, p1, p2, p3, mid) = (2u32, 3u32, 4u32, 5u32, 6u32, 7u32, 8u32, 9u32, 10u32);
    f.lg(0);
    f.i64c(0xffff_ffff);
    f.op(I64_AND);
    f.ls(alo);
    f.lg(0);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.ls(ahi);
    f.lg(1);
    f.i64c(0xffff_ffff);
    f.op(I64_AND);
    f.ls(blo);
    f.lg(1);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.ls(bhi);
    f.lg(alo);
    f.lg(blo);
    f.op(I64_MUL);
    f.ls(p0);
    f.lg(alo);
    f.lg(bhi);
    f.op(I64_MUL);
    f.ls(p1);
    f.lg(ahi);
    f.lg(blo);
    f.op(I64_MUL);
    f.ls(p2);
    f.lg(ahi);
    f.lg(bhi);
    f.op(I64_MUL);
    f.ls(p3);
    f.lg(p0);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.lg(p1);
    f.i64c(0xffff_ffff);
    f.op(I64_AND);
    f.op(I64_ADD);
    f.lg(p2);
    f.i64c(0xffff_ffff);
    f.op(I64_AND);
    f.op(I64_ADD);
    f.ls(mid);
    f.lg(p3);
    f.lg(p1);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.op(I64_ADD);
    f.lg(p2);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.op(I64_ADD);
    f.lg(mid);
    f.i64c(32);
    f.op(I64_SHR_U);
    f.op(I64_ADD);
    id
}

fn emit_smulh(m: &mut Module, ty: u32, umulh_id: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.locals = vec![I64; 2]; // 2 = a, 3 = b
    f.lg(0);
    f.ls(2);
    f.lg(1);
    f.ls(3);
    f.lg(2);
    f.lg(3);
    f.call(umulh_id);
    // high(a*b signed) = umulh(a,b) - (a >>s 63 & b) - (b >>s 63 & a)
    f.lg(2);
    f.i64c(63);
    f.op(I64_SHR_S);
    f.lg(3);
    f.op(I64_AND);
    f.op(I64_SUB);
    f.lg(3);
    f.i64c(63);
    f.op(I64_SHR_S);
    f.lg(2);
    f.op(I64_AND);
    f.op(I64_SUB);
    id
}

fn emit_udiv(m: &mut Module, ty: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.lg(1);
    f.op(I64_EQZ);
    f.op(IF);
    f.body.push(I64);
    f.i64c(0);
    f.op(ELSE);
    f.lg(0);
    f.lg(1);
    f.op(I64_DIV_U);
    f.end();
    id
}

fn emit_sdiv(m: &mut Module, ty: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.lg(1);
    f.op(I64_EQZ);
    f.op(IF);
    f.body.push(I64);
    f.i64c(0);
    f.op(ELSE);
    f.lg(0);
    f.i64c(i64::MIN);
    f.op(I64_EQ);
    f.lg(1);
    f.i64c(-1);
    f.op(I64_EQ);
    f.op(I32_AND);
    f.op(IF);
    f.body.push(I64);
    f.lg(0);
    f.op(ELSE);
    f.lg(0);
    f.lg(1);
    f.op(I64_DIV_S);
    f.end();
    f.end();
    id
}

fn emit_bswap(m: &mut Module, ty: u32, bits: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.locals = vec![I64; 1]; // 1 = accumulator, since the only parameter is 0
    let bytes = bits / 8;
    f.i64c(0);
    f.ls(1);
    for i in 0..bytes {
        let mask_shift = i * 8;
        let out_shift = (bytes - 1 - i) * 8;
        f.lg(1);
        f.lg(0);
        f.i64c(mask_shift as i64);
        f.op(I64_SHR_U);
        f.i64c(0xff);
        f.op(I64_AND);
        if out_shift != 0 {
            f.i64c(out_shift as i64);
            f.op(I64_SHL);
        }
        f.op(I64_OR);
        f.ls(1);
    }
    f.lg(1);
    if bits == 32 {
        f.i64c(0xffff_ffff);
        f.op(I64_AND);
    }
    id
}

/// Full 64-bit bit reversal; the 32-bit form is `rbit64(x) >> 32` at the call site.
fn emit_rbit(m: &mut Module, ty: u32) -> u32 {
    let id = m.add_func(ty);
    let f = m.func_mut(id);
    f.locals = vec![I64; 2]; // 1 = x, 2 = reversed bytes (the only parameter is 0)
    f.lg(0);
    f.ls(1);
    for (shift, mask) in [(1i64, 0x5555_5555_5555_5555u64), (2, 0x3333_3333_3333_3333), (4, 0x0f0f_0f0f_0f0f_0f0f)] {
        f.lg(1);
        f.i64c(shift);
        f.op(I64_SHR_U);
        f.i64c(mask as i64);
        f.op(I64_AND);
        f.lg(1);
        f.i64c(mask as i64);
        f.op(I64_AND);
        f.i64c(shift);
        f.op(I64_SHL);
        f.op(I64_OR);
        f.ls(1);
    }
    // Reverse the byte order of the swapped value, which has to stay put while the result is
    // assembled in the other local.
    f.lg(1);
    f.ls(2);
    f.i64c(0);
    f.ls(1);
    for i in 0..8 {
        let mask_shift = i * 8;
        let out_shift = (7 - i) * 8;
        f.lg(1);
        f.lg(2);
        f.i64c(mask_shift as i64);
        f.op(I64_SHR_U);
        f.i64c(0xff);
        f.op(I64_AND);
        if out_shift != 0 {
            f.i64c(out_shift as i64);
            f.op(I64_SHL);
        }
        f.op(I64_OR);
        f.ls(1);
    }
    f.lg(1);
    id
}

// ---------------------------------------------------------------- dispatcher

fn emit_run(ids: &Ids, layout: &Layout, ty: u32) -> Func {
    // Parameters: 0 = pc, 1 = sp, 2 = resume. The guest's registers are the module's globals, so
    // the dispatcher holds only the search it is doing and nothing that crosses a region.
    let mut f = Func::new(ty);
    const PC: u32 = 0;
    const SP: u32 = 1;
    const IDX: u32 = 3;
    const NEXT: u32 = 4;
    const STATUS: u32 = 5;
    const ENTRY: u32 = 6;
    const KEY: u32 = 7;
    const WANT: u32 = 8;
    const SLOTV: u32 = 9;
    const SLOTA: u32 = 10;
    const TBASE: u32 = 11;
    const TMASK: u32 = 12;
    f.locals = vec![I32, I64, I32, I32, I64, I64, I64, I32, I32, I32];

    // A resumed run takes the guest state the previous run left in the shadow, which is how the
    // host hands control back after it has translated the page the guest jumped into.
    f.lg(2);
    f.op(IF);
    f.body.push(0x40);
    for r in 0..31u32 {
        f.i32c(SHADOW as i32 + (r as i32) * 8);
        f.mem(I64_LOAD, 3, 0);
        f.gs(G_X0 + r);
    }
    f.i32c(SHADOW_SP as i32);
    f.mem(I64_LOAD, 3, 0);
    f.gs(G_SP);
    f.i32c(SHADOW_NZCV as i32);
    f.mem(I64_LOAD, 3, 0);
    f.gs(G_NZCV);
    f.i32c(SHADOW_PC as i32);
    f.mem(I64_LOAD, 3, 0);
    f.ls(PC);
    for r in 0..NVEC {
        f.i32c((SHADOW_V0 + r as u64 * 16) as i32);
        f.simd_mem(simd::V128_LOAD, 4, 0);
        f.gs(G_V0 + r);
    }
    f.op(ELSE);
    // A fresh run starts every register but the stack pointer at zero, which is what the kernel
    // hands a program at its entry point.
    for i in 0..31u32 {
        f.i64c(0);
        f.gs(G_X0 + i);
    }
    f.i64c(0);
    f.gs(G_NZCV);
    for i in 0..NVEC {
        f.v128c([0; 16]);
        f.gs(G_V0 + i);
    }
    f.lg(SP);
    f.gs(G_SP);
    f.end();

    // Where the table is and how wide it is now, which the host rewrites when it grows it between
    // runs. Nothing moves them while a run is inside wasm, so one load covers every dispatch of it.
    f.i32c(TABLE_AT as i32);
    f.mem(I32_LOAD, 2, 0);
    f.ls(TBASE);
    f.i32c(TABLE_AT as i32 + 4);
    f.mem(I32_LOAD, 2, 0);
    f.ls(TMASK);

    f.block(); // $exit, depth from inside the loop's ifs = 2
    f.loop_();
    if layout.trace {
        for i in 0..31u32 {
            f.i32c(SHADOW as i32 + (i as i32) * 8);
            f.gg(G_X0 + i);
            f.mem(I64_STORE, 3, 0);
        }
        f.i32c(SHADOW_SP as i32);
        f.gg(G_SP);
        f.mem(I64_STORE, 3, 0);
        for i in 0..NVEC {
            f.i32c((SHADOW_V0 + i as u64 * 16) as i32);
            f.gg(G_V0 + i);
            f.simd_mem(simd::V128_STORE, 4, 0);
        }
        f.i32c(SHADOW_PC as i32);
        f.lg(PC);
        f.mem(I64_STORE, 3, 0);
        // ring[idx & 255] = pc; idx++
        f.i32c(RING as i32);
        f.i32c(RING_IDX as i32);
        f.mem(I32_LOAD, 2, 0);
        f.i32c(255);
        f.op(I32_AND);
        f.i32c(4);
        f.op(I32_MUL);
        f.op(I32_ADD);
        f.lg(PC);
        f.wrap_i64();
        f.mem(I32_STORE, 2, 0);
        f.i32c(RING_IDX as i32);
        f.i32c(RING_IDX as i32);
        f.mem(I32_LOAD, 2, 0);
        f.i32c(1);
        f.op(I32_ADD);
        f.mem(I32_STORE, 2, 0);
    }
    // Dispatch: open addressing on `(pc >> 2) & mask`. A slot holds `[payload][pad][tag]`, the
    // payload being region + 1 above the block index and the tag being the whole 64-bit key plus
    // one, so an empty slot reads zero and two pcs 4 GiB apart are two slots. A pc that no block
    // starts at leaves the slot zero, which reports an untranslated jump.
    f.lg(PC);
    f.i64c(2);
    f.op(I64_SHR_U);
    f.lt(KEY); // key
    f.lg(KEY);
    f.i64c(1);
    f.op(I64_ADD);
    f.ls(WANT); // want
    // One entry of the probe's own answer, kept where a repeat of it costs three loads instead of a
    // hash and a walk. It is validated against the table's tag every time, so a table the host moved
    // or an entry it cleared falls through to the probe rather than dispatching to a stale region.
    f.block(); // $cached
    f.i32c(DISPATCH_CACHE as i32);
    f.mem(I32_LOAD, 2, 0);
    f.ls(SLOTA);
    f.lg(SLOTA);
    f.op(IF);
    f.body.push(0x40);
    f.lg(SLOTA);
    f.mem(I64_LOAD, 3, 8);
    f.lg(WANT);
    f.op(I64_EQ);
    f.lg(SLOTA);
    f.mem(I32_LOAD, 2, 0);
    f.ls(IDX);
    f.lg(IDX);
    f.op(I32_EQZ);
    f.op(I32_EQZ);
    f.op(I32_AND);
    f.op(IF);
    f.body.push(0x40);
    f.br(2); // $cached
    f.end();
    f.end();

    f.block(); // $found
    // The cache above overwrites the slot index, so where the walk starts is computed here, once per
    // dispatch, rather than before the cache is consulted.
    f.lg(KEY);
    f.lg(TMASK);
    f.op(I64_EXTEND_I32_U);
    f.op(I64_AND);
    f.wrap_i64();
    f.ls(IDX); // slot

    f.loop_();
    f.lg(TBASE);
    f.lg(IDX);
    f.i32c(TABLE_SLOT_SHIFT as i32);
    f.op(I32_SHL);
    f.op(I32_ADD);
    f.lt(SLOTA);
    f.lg(SLOTA);
    f.mem(I64_LOAD, 3, 8); // tag, at the top of the slot
    f.lt(SLOTV);

    // tag match: the slot is this block
    f.lg(SLOTV);
    f.lg(WANT);
    f.op(I64_EQ);
    f.op(IF);
    f.body.push(0x40);
    if layout.track_slots {
        f.lg(SLOTA);
        f.i32c(1);
        f.mem(I32_STORE8, 0, SLOT_USED);
    }
    f.i32c(DISPATCH_CACHE as i32);
    f.lg(SLOTA);
    f.mem(I32_STORE, 2, 0);
    f.lg(SLOTA);
    f.mem(I32_LOAD, 2, 0); // payload
    f.ls(IDX);
    f.br(2); // $found
    f.end();

    // empty slot: nothing translated at this pc
    f.lg(SLOTV);
    f.op(I64_EQZ);
    f.op(IF);
    f.body.push(0x40);
    f.i32c(0);
    f.ls(IDX);
    f.br(2); // $found
    f.end();

    f.lg(IDX);
    f.i32c(1);
    f.op(I32_ADD);
    f.lg(TMASK);
    f.op(I32_AND);
    f.ls(IDX);
    f.br(0); // keep probing
    f.end(); // loop
    f.end(); // $found
    f.end(); // $cached

    f.lg(IDX);
    f.op(I32_EQZ);
    f.op(IF);
    f.body.push(0x40);
    f.i32c(2);
    f.ls(STATUS);
    f.br(2);
    f.end();

    // block index = word & 0xfff, region slot = (word >> 12) - 1
    f.lg(IDX);
    f.i32c(BLOCK_MASK as i32);
    f.op(I32_AND);
    f.ls(ENTRY); // entry block
    f.lg(IDX);
    f.i32c(BLOCK_BITS as i32);
    f.op(I32_SHR_U);
    f.i32c(1);
    f.op(I32_SUB);
    f.ls(IDX); // table slot

    f.i32c(SHADOW_PC as i32);
    f.lg(PC);
    f.mem(I64_STORE, 3, 0);
    f.lg(ENTRY); // entry block
    f.lg(IDX); // table slot, popped by call_indirect last
    f.op(CALL_INDIRECT);
    uleb(&mut f.body, ids.ty_region as u64);
    uleb(&mut f.body, 0);

    f.ls(NEXT); // next

    // A region handed back a next pc of zero: the guest stopped, either because a syscall wants the
    // host or because it jumped to an address no block starts at. Status 1 says so; 2 is a pc that
    // needs translating.
    f.lg(NEXT);
    f.op(I64_EQZ);
    f.op(IF);
    f.body.push(0x40);
    f.i32c(1);
    f.ls(STATUS);
    f.br(2);
    f.end();

    f.lg(NEXT);
    f.ls(PC);
    f.br(0);
    f.end(); // loop
    f.end(); // exit block

    for i in 0..31u32 {
        f.i32c(SHADOW as i32 + (i as i32) * 8);
        f.gg(G_X0 + i);
        f.mem(I64_STORE, 3, 0);
    }
    f.i32c(SHADOW_SP as i32);
    f.gg(G_SP);
    f.mem(I64_STORE, 3, 0);
    for i in 0..NVEC {
        f.i32c((SHADOW_V0 + i as u64 * 16) as i32);
        f.gg(G_V0 + i);
        f.simd_mem(simd::V128_STORE, 4, 0);
    }
    f.i32c(SHADOW_NZCV as i32);
    f.gg(G_NZCV);
    f.mem(I64_STORE, 3, 0);
    f.i32c(SHADOW_PC as i32);
    f.lg(PC);
    f.mem(I64_STORE, 3, 0);
    f.lg(STATUS);
    f
}



/// All ones in the low 64 bits and zeros above: what a D-register operation writes.
/// The sign bit of every lane: what `fneg` flips and `fabs` clears.
fn sign_mask(double: bool) -> [u8; 16] {
    let width = if double { 8 } else { 4 };
    let mut m = [0u8; 16];
    for lane in 0..16 / width {
        m[lane * width + width - 1] = 0x80;
    }
    m
}

/// The smallest normal of a width, which is where FZ starts flushing.
fn min_normal(double: bool) -> u64 {
    if double {
        0x0010_0000_0000_0000
    } else {
        0x0080_0000
    }
}

/// The quiet NaN with no payload that DN puts in place of every NaN result.
fn default_nan(double: bool) -> u64 {
    if double {
        0x7ff8_0000_0000_0000
    } else {
        0x7fc0_0000
    }
}

/// One float spread across every lane of a register, which is how a constant meets a vector op.
fn lane_repeat(double: bool, wide: u64, narrow: u32) -> [u8; 16] {
    let mut out = [0u8; 16];
    if double {
        for half in 0..2 {
            out[half * 8..half * 8 + 8].copy_from_slice(&wide.to_le_bytes());
        }
    } else {
        for lane in 0..4 {
            out[lane * 4..lane * 4 + 4].copy_from_slice(&narrow.to_le_bytes());
        }
    }
    out
}

fn low_half_mask() -> [u8; 16] {
    let mut out = [0xffu8; 16];
    for b in 8..16 {
        out[b] = 0;
    }
    out
}

/// A per-lane mask of the low `bits` bits, for the insert-style shifts.
fn low_bits_mask(esize: u32, bits: u32) -> [u8; 16] {
    let mut out = [0u8; 16];
    let lane_bytes = (esize / 8) as usize;
    let masked = if bits >= esize { u64::MAX } else { (1u64 << bits) - 1 };
    for lane in 0..(16 / lane_bytes) {
        for b in 0..lane_bytes {
            out[lane * lane_bytes + b] = ((masked >> (8 * b)) & 0xff) as u8;
        }
    }
    out
}

/// All ones in the first lane and zeros above: the shape of a result reduced across the lanes.
fn lane_zero_mask(size: u32) -> [u8; 16] {
    let mut out = [0u8; 16];
    for b in 0..(1usize << size) {
        out[b] = 0xff;
    }
    out
}

/// A per-lane mask of everything above the low `bits` bits.
fn high_bits_mask(esize: u32, bits: u32) -> [u8; 16] {
    low_bits_mask(esize, bits).map(|b| !b)
}

/// A per-lane constant, used for the rounding bias of a rounding narrowing shift.
fn round_mask(esize: u32, value: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    let lane_bytes = (esize / 8) as usize;
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = ((value >> (8 * (i % lane_bytes))) & 0xff) as u8;
    }
    out
}

/// The byte shuffle for zip1/zip2/uzp1/uzp2/trn1/trn2 at one element width.
/// `bytes` is how much of the destination the form writes: 8 for the 64-bit forms, whose lanes
/// come from the low half of each operand only.
fn permute_mask(size: u32, op: u32, bytes: u32) -> Option<[u8; 16]> {
    let lane = 1u32 << size;
    let lanes = bytes / lane;
    let half = lanes / 2;
    let mut m = [0u8; 16];
    let mut put = |dst_lane: u32, src_lane: u32, from_b: bool| {
        for b in 0..lane {
            m[(dst_lane * lane + b) as usize] =
                (src_lane * lane + b) as u8 + if from_b { 16 } else { 0 };
        }
    };
    match op {
        0b00111 => {
            // zip1: interleave the low halves
            for i in 0..half {
                put(i * 2, i, false);
                put(i * 2 + 1, i, true);
            }
        }
        0b01111 => {
            // zip2: interleave the high halves
            for i in 0..half {
                put(i * 2, half + i, false);
                put(i * 2 + 1, half + i, true);
            }
        }
        0b00011 => {
            // uzp1: the even lanes of both
            for i in 0..half {
                put(i, i * 2, false);
                put(half + i, i * 2, true);
            }
        }
        0b01011 => {
            // uzp2: the odd lanes of both
            for i in 0..half {
                put(i, i * 2 + 1, false);
                put(half + i, i * 2 + 1, true);
            }
        }
        0b00101 => {
            // trn1: even lanes interleaved
            for i in 0..half {
                put(i * 2, i * 2, false);
                put(i * 2 + 1, i * 2, true);
            }
        }
        0b01101 => {
            // trn2: odd lanes interleaved
            for i in 0..half {
                put(i * 2, i * 2 + 1, false);
                put(i * 2 + 1, i * 2 + 1, true);
            }
        }
        _ => return None,
    }
    Some(m)
}


/// Reverse the element order within each 64-bit half, for the element width `size` codes.
fn rev64_mask(size: u32) -> [u8; 16] {
    let lane = 1u32 << size;
    let per_half = 8 / lane;
    let mut m = [0u8; 16];
    for half in 0..2 {
        for i in 0..per_half {
            for b in 0..lane {
                m[(half * 8 + i * lane + b) as usize] = (half * 8 + (per_half - 1 - i) * lane + b) as u8;
            }
        }
    }
    m
}

/// Reverse the bytes of every group of `group` bytes.
/// Swap the two halfwords of every 4-byte group: `rev32` on 16-bit elements.
fn swap_halfword_mask() -> [u8; 16] {
    let mut m = [0u8; 16];
    for g in 0..4u32 {
        for b in 0..4u32 {
            m[(g * 4 + b) as usize] = (g * 4 + (b ^ 2)) as u8;
        }
    }
    m
}

fn rev_group_mask(group: u32) -> [u8; 16] {
    let mut m = [0u8; 16];
    let groups = 16 / group;
    for g in 0..groups {
        for b in 0..group {
            m[(g * group + b) as usize] = (g * group + (group - 1 - b)) as u8;
        }
    }
    m
}

// ---------------------------------------------------------------- SIMD shuffle masks
//
// The wasm shuffle takes a byte index per result byte: 0..15 selects from the first operand, 16..31
// from the second. These build the index patterns a NEON operation needs, at translate time.

/// The even lanes of one operand packed into its low half, and the odd ones the same way: what a
/// pairwise sum adds up, one lane per pair.
fn pair_masks_low(size: u32) -> ([u8; 16], [u8; 16]) {
    let lane = 1usize << size;
    let pairs = 8 / lane;
    let mut even = [0u8; 16];
    let mut odd = [0u8; 16];
    for i in 0..pairs {
        for b in 0..lane {
            even[i * lane + b] = ((2 * i) * lane + b) as u8;
            odd[i * lane + b] = ((2 * i + 1) * lane + b) as u8;
        }
    }
    (even, odd)
}

/// Even lanes of both operands, then odd lanes of both: the layout of a pairwise operation.
fn pair_masks(size: u32) -> ([u8; 16], [u8; 16]) {
    let lane = 1u32 << size;
    let half = (16 / lane) / 2;
    let mut even = [0u8; 16];
    let mut odd = [0u8; 16];
    for i in 0..half {
        for b in 0..lane {
            even[((i * lane) + b) as usize] = ((i * 2 * lane) + b) as u8;
            even[(((half + i) * lane) + b) as usize] = (16 + (i * 2 * lane) + b) as u8;
            odd[((i * lane) + b) as usize] = (((i * 2 + 1) * lane) + b) as u8;
            odd[(((half + i) * lane) + b) as usize] = (16 + ((i * 2 + 1) * lane) + b) as u8;
        }
    }
    (even, odd)
}

/// Where the bytes of one register of an interleaved access come from: register `i` of `count` holds
/// the elements at `j*count + i`, so its bytes are spread over every register of the structure. The
/// mask takes the ones that live in the pair `pair`, and `keep` is the byte mask that zeroes the
/// lanes the pair does not fill: every byte of a shuffle index has to name a lane.
fn struct_load_mask(count: u32, lanes: u32, e: u32, i: u32, pair: u32, bytes: u32) -> ([u8; 16], [u8; 16]) {
    let mut mask = [0u8; 16];
    let mut keep = [0u8; 16];
    for k in 0..bytes {
        let m = (k / e) * count + i;
        let (s, l) = (m / lanes, m % lanes);
        if s == pair * 2 {
            mask[k as usize] = (l * e + k % e) as u8;
            keep[k as usize] = 0xff;
        } else if s == pair * 2 + 1 {
            mask[k as usize] = (16 + l * e + k % e) as u8;
            keep[k as usize] = 0xff;
        }
    }
    (mask, keep)
}

/// The other direction: the bytes of word `p` of the interleaved stream, which the store writes out,
/// taken from the registers of the structure.
fn struct_store_mask(count: u32, e: u32, p: u32, pair: u32, bytes: u32) -> ([u8; 16], [u8; 16]) {
    let mut mask = [0u8; 16];
    let mut keep = [0u8; 16];
    for k in 0..bytes {
        let at = p * bytes + k;
        let m = at / e;
        let (s, l) = (m % count, m / count);
        if s == pair * 2 {
            mask[k as usize] = (l * e + at % e) as u8;
            keep[k as usize] = 0xff;
        } else if s == pair * 2 + 1 {
            mask[k as usize] = (16 + l * e + at % e) as u8;
            keep[k as usize] = 0xff;
        }
    }
    (mask, keep)
}

/// Move lanes `width..2*width` down onto `0..width`, for one step of a reduction.
/// Where the even and odd lanes of a pairwise FP operation come from, by lane width in bytes and how
/// many lanes of each source it covers.
fn fp_pair_masks(lane: u32, lanes: u32) -> ([u8; 16], [u8; 16]) {
    let (lane, lanes) = (lane as usize, lanes as usize);
    let mut even = [0u8; 16];
    let mut odd = [0u8; 16];
    for i in 0..lanes / 2 {
        for b in 0..lane {
            even[i * lane + b] = (2 * i * lane + b) as u8;
            odd[i * lane + b] = ((2 * i + 1) * lane + b) as u8;
            even[(lanes / 2 + i) * lane + b] = (16 + 2 * i * lane + b) as u8;
            odd[(lanes / 2 + i) * lane + b] = (16 + (2 * i + 1) * lane + b) as u8;
        }
    }
    (even, odd)
}

/// The two halves of a register swapped, which folds the lanes of a `d` register together.
fn swap_halves_mask() -> [u8; 16] {
    let mut m = [0u8; 16];
    for i in 0..8 {
        m[i] = (i + 8) as u8;
        m[i + 8] = i as u8;
    }
    m
}

/// The 32-bit words of each half swapped, the second fold of a four-lane reduction.
fn swap_words_mask() -> [u8; 16] {
    let mut m = [0u8; 16];
    for half in 0..2 {
        for w in 0..2 {
            for b in 0..4 {
                m[half * 8 + w * 4 + b] = (half * 8 + (1 - w) * 4 + b) as u8;
            }
        }
    }
    m
}

fn halve_mask(size: u32, width: u32) -> [u8; 16] {
    let lane = 1u32 << size;
    let mut m = [0u8; 16];
    for j in 0..width {
        for b in 0..lane {
            m[((j * lane) + b) as usize] = (((j + width) * lane) + b) as u8;
        }
    }
    m
}

/// The low half of every source lane, packed into one half of the result and taken from the second
/// shuffle operand. The other half comes from the first operand: zeros for `xtn`, the destination
/// for `xtn2`.
fn narrow_mask(size: u32, into_high: bool) -> [u8; 16] {
    let dlane = 1u32 << size;
    let mut m = [0u8; 16];
    for b in 0..8 {
        m[b as usize] = b as u8;
    }
    let base = if into_high { 8 } else { 0 };
    for j in 0..(8 / dlane) {
        for b in 0..dlane {
            m[(base + j * dlane + b) as usize] = (16 + j * 2 * dlane + b) as u8;
        }
    }
    m
}

/// The high byte of every lane: what a narrowing add takes from a wider sum.
fn high_half_mask(size: u32) -> [u8; 16] {
    let slane = 1u32 << size;
    let mut m = [0u8; 16];
    for j in 0..(16 / slane) {
        for b in 0..(slane / 2) {
            m[(j * (slane / 2) + b) as usize] = (16 + j * slane + slane / 2 + b) as u8;
        }
    }
    m
}

/// The 128-bit value of a `movi`/`mvni`, built at translate time from the modified immediate fields.
fn modified_immediate(q: bool, op: bool, cmode: u32, imm8: u32) -> [u8; 16] {
    let bytes = if q { 16 } else { 8 }; // a Q register or a D one
    let mut out = [0u8; 16];
    let (lane, shift, low_ones) = match cmode {
        0b0000 => (4, 0, false),
        0b0010 => (4, 8, false),
        0b0100 => (4, 16, false),
        0b0110 => (4, 24, false),
        0b1000 => (2, 0, false),
        0b1010 => (2, 8, false),
        0b1100 => (4, 8, true),  // the masked forms fill the bits under the immediate
        0b1101 => (4, 16, true),
        0b1110 => (1, 0, false), // 8-bit lanes, either 8 or 16 of them
        _ => (1, 0, false),
    };
    // The bitmask form, which the assembler writes as `movi <Vd>.2d, #<imm64>`: each bit of imm8
    // becomes one whole byte of the 64-bit pattern, which both halves repeat when Q is set.
    if cmode == 0b1110 && op || cmode == 0b1111 && !op {
        for i in 0..bytes {
            out[i] = if (imm8 >> (i % 8)) & 1 == 1 { 0xff } else { 0x00 };
        }
        return out;
    }
    let width = lane as usize;
    let mut pattern = (imm8 as u64) << shift;
    if low_ones {
        pattern |= (1u64 << shift) - 1;
    }
    for i in 0..bytes {
        let byte = ((pattern >> (8 * (i % width))) & 0xff) as u8;
        out[i] = if op { !byte } else { byte };
    }
    out
}
// ---------------------------------------------------------------- region bodies
//
// Invariant: a register local always holds the architecturally correct 64-bit value, so the top 32
// bits of a register are zero after any W-register write. An operation knows its own width, and a
// 32-bit operation masks its result before storing.

/// Emit one region, and when that fails, emit it again with refusals turned into traps.
///
/// A stored address that leads to code with one instruction this machine does not translate must
/// cost that instruction, not the function around it: the first attempt refuses the whole region,
/// the second traps at the words it cannot translate and leaves the rest working.
fn region_body(
    region: &Region,
    layout: &Layout,
    ids: &Ids,
    unsupported: &mut Vec<(u64, String)>,
    bytes: &mut Bytes,
    next_cell: usize,
) -> Result<(Func, BTreeSet<u64>, Exits, Vec<(u64, u64)>, usize), String> {
    let mut first = Vec::new();
    let mut exits = Exits::default();
    match RegionEmitter::new(region, layout, ids, &mut first, &mut exits, bytes, next_cell).emit() {
        Ok((body, pcs, links, cells)) => {
            unsupported.extend(first);
            Ok((body, pcs, exits, links, cells))
        }
        Err(_) if !layout.allow_undefined => {
            let lenient = Layout { allow_undefined: true, ..*layout };
            let mut second = Vec::new();
            let mut exits = Exits::default();
            match RegionEmitter::new(region, &lenient, ids, &mut second, &mut exits, bytes, next_cell)
                .emit()
            {
                Ok((body, pcs, links, cells)) => {
                    unsupported.extend(second);
                    Ok((body, pcs, exits, links, cells))
                }
                Err(e) => {
                    unsupported.extend(second);
                    Err(e)
                }
            }
        }
        Err(e) => {
            unsupported.extend(first);
            Err(e)
        }
    }
}

/// A region that no amount of retrying can emit becomes a trap that names where it started.
fn trap_body(ty_region: u32, entry: u64, ids: &Ids) -> Func {
    let mut f = Func::new(ty_region);
    f.i32c(trap::REFUSED);
    f.i64c(entry as i64);
    f.i32c(entry as i32);
    f.call(ids.trap);
    f.op(UNREACHABLE);
    f
}

/// Emit one region per entry, and remember the ones that could not be emitted.
///
/// A region is discovered from one entry and runs on until the next, so an entry that is not code
/// at all (a stored value, or a word of data that decodes as a call) can swallow real functions
/// that nothing else marked. Such a region keeps only its first block as a trap: the rest of its
/// block starts are left out of the dispatch table, so reaching one of them stops the run and the
/// host translates that address as a page of its own, from the code it really is.
fn emit_regions(
    regions: &[Region],
    layout: &Layout,
    ids: &Ids,
    ty_region: u32,
    unsupported: &mut Vec<(u64, String)>,
    what: &str,
) -> (Vec<Func>, Vec<bool>, BTreeSet<u64>, Vec<(u64, u64)>, usize) {
    let mut bodies = Vec::with_capacity(regions.len());
    let mut failed = Vec::with_capacity(regions.len());
    let mut handed = BTreeSet::new();
    let mut links = Vec::new();
    // Where the next region starts allocating in the arena: a static call site takes one cell and
    // an indirect one four, so the cursor is what the host has to advance by, not the site count.
    let mut cells_used = 0usize;
    let mut exits = Exits::default();
    let mut bytes = Bytes { report: std::env::var_os("KOINEVM_BYTES").is_some(), ..Bytes::default() };
    for region in regions {
        let entry = region.blocks[0].addr;
        match region_body(region, layout, ids, unsupported, &mut bytes, cells_used) {
            Ok((body, pcs, counted, found, cells)) => {
                bodies.push(body);
                failed.push(false);
                // A pc the poll hands the host can be resumed at, so every key of a map needs a
                // dispatch slot of its own whether or not anything branches to it.
                handed.extend(region.maps.keys().copied());
                handed.extend(pcs);
                exits += counted;
                links.extend(found);
                cells_used = cells;
            }
            Err(e) => {
                unsupported.push((entry, e));
                bodies.push(trap_body(ty_region, entry, ids));
                failed.push(true);
            }
        }
    }
    if std::env::var_os("KOINEVM_EXITS").is_some() {
        exits.print(what);
    }
    if bytes.report {
        bytes.print(what);
    }
    (bodies, failed, handed, links, cells_used)
}

/// The address an instruction sits at is the key its refusal is recorded under, so the message
/// does not repeat it: a sweep adds messages up, and they have to match.
fn unaddressed(why: &str) -> &str {
    match why.rfind(" at 0x") {
        Some(i) => &why[..i],
        None => why,
    }
}

/// Which operation left the flags a fused branch reads, which is what decides how carry and
/// overflow come out of the operands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlagOp {
    Add,
    Sub,
    Logic,
}

/// What each region exit site came from. Every one of them shuffles the register file through the
/// dispatcher, and each cause is a different fix, so a run says how much of the shuffle is which:
/// `KOINEVM_EXITS=1` prints the totals of the module being translated.
#[derive(Default, Clone, Copy)]
struct Exits {
    /// A `bl` or `blr`, handing the callee to the dispatcher.
    call: u64,
    /// A `ret`, or a register `br`, handing back whatever x30 holds.
    ret: u64,
    /// A branch, or a block's fallthrough, whose target another region owns.
    branch: u64,
    syscall: u64,
    poll: u64,
}

impl std::ops::AddAssign for Exits {
    fn add_assign(&mut self, o: Self) {
        self.call += o.call;
        self.ret += o.ret;
        self.branch += o.branch;
        self.syscall += o.syscall;
        self.poll += o.poll;
    }
}

impl Exits {
    fn total(&self) -> u64 {
        self.call + self.ret + self.branch + self.syscall + self.poll
    }

    fn print(&self, what: &str) {
        eprintln!(
            "exits {what}: {} sites, call {}, ret {}, branch {}, syscall {}, poll {}",
            self.total(),
            self.call,
            self.ret,
            self.branch,
            self.syscall,
            self.poll
        );
    }
}

/// Where a region's body bytes go, in the categories that a fix would act on: `KOINEVM_BYTES=1`
/// prints them beside the module's sections, so the next thing to look at is a number.
#[derive(Default)]
struct Bytes {
    /// Whether `KOINEVM_BYTES` asked for the report, read once rather than at every instruction.
    report: bool,
    /// The stack guard, the FPCR refresh and the poll budget a region starts from.
    prologue: usize,
    /// The block structure the region dispatches its own jumps through: the loop, one `block` per
    /// block, and the `br_table`.
    dispatch: usize,
    /// Guest instructions.
    guest: usize,
    /// Terminators that stay inside the region, and the `bl`/`ret` machinery that is not the exit.
    control: usize,
    /// The pc and `return` a region hands the dispatcher.
    exit: usize,
    poll: usize,
    trace: usize,
    /// Bytes that name the guest's register file, one `global.get`/`global.set`.
    reg: usize,
    /// Bytes that name a scratch local instead.
    scratch: usize,
    other: usize,
    /// Register file reads, writes, writes dead within their block, and writes nothing in the
    /// region reads afterwards.
    traffic: (u64, u64, u64, u64),
    /// Bytes spent truncating to 32 bits and widening back, which a W-form instruction pays on
    /// every value it names.
    narrow: usize,
    by_local: [usize; 32],
    by_insn: HashMap<String, (usize, usize)>,
    n_insns: u64,
}

impl Bytes {
    fn print(&self, what: &str) {
        let total = self.prologue + self.dispatch + self.guest + self.control + self.exit + self.poll + self.trace;
        let pct = |n: usize| if total == 0 { 0.0 } else { 100.0 * n as f64 / total as f64 };
        eprintln!(
            "bytes {what}: {total} in regions: guest {} ({:.1}%), dispatch {} ({:.1}%), control {} ({:.1}%), exit {} ({:.1}%), poll {} ({:.1}%), prologue {} ({:.1}%), trace {}",
            self.guest, pct(self.guest),
            self.dispatch, pct(self.dispatch),
            self.control, pct(self.control),
            self.exit, pct(self.exit),
            self.poll, pct(self.poll),
            self.prologue, pct(self.prologue),
            self.trace
        );
        eprintln!(
            "  of those bytes: register file {} ({:.1}% of the body), scratch locals {} ({:.1}%), other globals {}",
            self.reg, 100.0 * self.reg as f64 / total as f64,
            self.scratch, 100.0 * self.scratch as f64 / total as f64,
            self.other
        );
        eprintln!("  width fixups: {} bytes ({:.1}% of the body)", self.narrow, pct(self.narrow));
        eprintln!("  {} guest instructions, {:.1} bytes each", self.n_insns, self.guest as f64 / self.n_insns.max(1) as f64);
        let mut top: Vec<(usize, usize)> = self.by_local.iter().copied().enumerate().filter(|&(_, n)| n > 0).collect();
        top.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        for (i, n) in top {
            eprintln!("    local {i}: {n} bytes ({:.1}%)", pct(n));
        }
        let mut ins: Vec<(&String, &(usize, usize))> = self.by_insn.iter().collect();
        ins.sort_by_key(|&(_, n)| std::cmp::Reverse(n.1));
        for (k, (c, n)) in ins.iter().take(16) {
            eprintln!("    {k}: {n} bytes ({:.1}%), {c} instructions, {:.1} each", pct(*n), *n as f64 / *c as f64);
        }
        let (r, w, db, dr) = self.traffic;
        eprintln!(
            "  register file access: {r} reads, {w} writes, {db} writes dead in their block, {dr} written with nothing after them in the region"
        );
    }
}

/// The instruction name the byte report counts under.
fn debug_name(insn: &Insn) -> String {
    let d = format!("{insn:?}");
    d.split([' ', '{', '(']).next().unwrap_or("?").to_string()
}

/// The branch a comparison can answer directly: the last two instructions of a block are a
/// flag-setting instruction whose flags nothing else reads and the conditional branch that reads
/// them. Returns the index of the branch and its condition.
fn fused_branch(insns: &[(u64, Insn)], k: usize) -> Option<(usize, u32)> {
    let last = insns.len().checked_sub(1)?;
    if k + 1 != last {
        return None;
    }
    let Insn::BCond { cond, .. } = insns[k + 1].1 else { return None };
    let fusable = match insns[k].1 {
        Insn::AddSubImm { setflags: true, .. }
        | Insn::AddSubReg { setflags: true, .. }
        | Insn::AddSubExt { setflags: true, .. } => true,
        Insn::LogicalImm { opc: 3, .. } | Insn::LogicalReg { opc: 3, .. } => true,
        _ => false,
    };
    fusable.then_some((k + 1, cond))
}

/// Whether the region holds a branch back to itself or before it, which is what makes it a loop
/// rather than a run of blocks that ends in the dispatcher.
fn loops(region: &Region) -> bool {
    for block in &region.blocks {
        for &(pc, ref insn) in block.insns.iter() {
            let offset = match *insn {
                Insn::B { offset } | Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } => offset,
                Insn::Tbz { offset, .. } => offset,
                _ => continue,
            };
            if ((pc as i64) + offset) as u64 <= pc {
                return true;
            }
        }
    }
    false
}

/// How many places the body of a region would leave wasm through, not counting the poll a backward
/// branch gets: a poll is taken once in a thousand branches, and a call, a syscall or a branch out
/// of the region is taken as often as the loop around it runs.
fn hot_exits(region: &Region) -> usize {
    let mut n = 0;
    for block in &region.blocks {
        let Some(&(pc, insn)) = block.insns.last() else { continue };
        n += match insn {
            Insn::Svc | Insn::Ret { .. } => 1,
            Insn::Bl { offset } => usize::from(!region.index_of.contains_key(&(((pc as i64) + offset) as u64))),
            Insn::B { offset } | Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } | Insn::Tbz { offset, .. } => {
                usize::from(!region.index_of.contains_key(&(((pc as i64) + offset) as u64)))
            }
            _ => 0,
        };
    }
    n
}

struct RegionEmitter<'a> {
    f: Func,
    region: &'a Region,
    layout: &'a Layout,
    ids: &'a Ids,
    unsupported: &'a mut Vec<(u64, String)>,
    /// Every pc this region hands the dispatcher: what it returns, and the return addresses a `ret`
    /// produces. Each one needs a dispatch slot, and a block that is not here needs none.
    handed: BTreeSet<u64>,
    links: Vec<(u64, u64)>,
    next_cell: usize,
    exits: &'a mut Exits,
    bytes: &'a mut Bytes,
    open: u32,
    cur_pc: u64,
    /// Whether the instruction being emitted is a 64-bit vector form, whose destination keeps the
    /// upper half clear.
    narrow: bool,
    /// Where a `ret` in the block being emitted goes when it is the body of a callee this region
    /// inlined: the pc the caller of that callee continues at.
    ret_pc: Option<u64>,
    /// Where each block's accesses sit in the trail.
    spans: Vec<(usize, usize)>,
    /// Whether the body emitted reads the FPCR, which is when its entry has to load it.
    fpcr_read: bool,
    /// Where a body whose registers are its own locals writes them back before it leaves: the
    /// offsets the body recorded, filled in once the last write to the file is known.
    sync_outs: Vec<usize>,
    /// The region's own flag liveness, which decides whether a flag write is work or waste and
    /// whether a comparison can reach its branch without passing through the packed flag word.
    facts: crate::ir::Flags,
    /// Whether the flags the instruction being emitted writes are read again by nothing.
    flags_dead: bool,
    /// Set while emitting a flag-setting instruction that the branch after it consumes directly:
    /// the flags are not written to the register file, the condition is answered here instead.
    fuse: Option<u32>,
    /// The stack frames this region proved at entry, and which block is being emitted.
    frame: crate::ir::Frame,
    block: usize,
    /// Whether the region holds a branch back to itself, which is when its poll budget can be
    /// spent and has to be handed back at an exit.
    region_loops: bool,
    /// Whether the region's entry proved the stack sits in the first memory, so every access
    /// through `sp` can skip the chunk test.
    stack_in_first_memory: bool,
    /// Set while emitting an access the frame proof covers, whose page check is then not needed.
    proved: bool,
    /// Set while emitting an access whose address the region's entry proved sits in the first
    /// memory, which is what lets it skip the chunk test every access otherwise pays.
    near: bool,
}

impl<'a> RegionEmitter<'a> {
    fn new(
        region: &'a Region,
        layout: &'a Layout,
        ids: &'a Ids,
        unsupported: &'a mut Vec<(u64, String)>,
        exits: &'a mut Exits,
        bytes: &'a mut Bytes,
        next_cell: usize,
    ) -> Self {
        let mut f = Func::new(ids.ty_region);
        let mut scratch = vec![
            I32, I64, I64, I64, I64, I64, I32, V128, V128, V128, V128, V128, F64, F64, F32, I32, I32,
            I32,
        ];
        // Carrying the file in the function's own locals pays over a loop that repeats, and only
        // there: the move costs one instruction per register it touches, twice, and the accesses it
        // saves are worth it only if the loop comes round. A loop that leaves wasm on its way round
        // does not pay either, because the move then happens each time the call, the syscall or the
        // branch out is taken, which is as often as the loop runs.
        let inline = if loops(region) && hot_exits(region) <= 1 { Some(1) } else { None };
        if inline.is_some() {
            let mut types: Vec<u8> = Vec::with_capacity(NR as usize + NVEC as usize + scratch.len());
            types.extend(std::iter::repeat(I64).take(NR as usize));
            types.extend(std::iter::repeat(V128).take(NVEC as usize));
            types.append(&mut scratch);
            f.locals = types;
        } else {
            f.locals = scratch;
        }
        f.regs = Some(RegFile { first: G_X0, registers: NR + NVEC, locals: P_ENTRY, inline });
        let facts = crate::ir::Flags::of(region);
        let frame = crate::ir::Frame::of(region);
        RegionEmitter {
            f,
            region,
            layout,
            ids,
            unsupported,
            handed: BTreeSet::new(),
            links: Vec::new(),
            next_cell,
            exits,
            bytes,
            open: 0,
            cur_pc: 0,
            narrow: false,
            ret_pc: None,
            spans: Vec::new(),
            fpcr_read: false,
            sync_outs: Vec::new(),
            facts,
            flags_dead: false,
            fuse: None,
            frame,
            block: 0,
            proved: false,
            near: false,
            stack_in_first_memory: false,
            region_loops: loops(region),
        }
    }

    fn emit(mut self) -> Result<(Func, BTreeSet<u64>, Vec<(u64, u64)>, usize), String> {
        // A dispatch the poll stops on leaves the region at one of these blocks, and only a slot of
        // the dispatcher names a block that is not a region's first: which one it is is the runtime
        // value, so every block gets the slot.
        if !self.region.maps.is_empty() {
            self.handed.extend(self.region.blocks.iter().map(|b| b.addr));
        }
        // Where the file comes back from the globals, before the stack guard reads it.
        let entry_at = self.f.body.len();
        let prologue_at = self.f.body.len();
        let n = self.region.blocks.len();
        // Every access through the stack pointer pays the chunk test, and the stack the plan gives
        // a process is in the first memory by construction. Proving it here, once, is what lets
        // those accesses skip the test - and a stack that a guest put past the first memory stops
        // the run at its entry instead of reading the wrong one.
        let stack_uses = self.region.blocks.iter().any(|b| {
            b.insns
                .iter()
                .any(|(_, i)| matches!(i, Insn::LoadStore { rn: 31, .. } | Insn::LoadStorePair { rn: 31, .. }))
        });
        self.stack_in_first_memory = stack_uses && self.layout.chunks > 1;
        if self.stack_in_first_memory {
            self.f.lg(31);
            self.f.i64c(CHUNK_BYTES as i64 - 1);
            self.f.op(I64_GT_U);
            self.f.op(IF);
            self.f.body.push(0x40);
            self.f.i32c(trap::STACK);
            self.f.lg(31);
            self.f.i32c(self.region.blocks[0].addr as i32);
            self.f.call(self.ids.trap);
            self.f.op(UNREACHABLE);
            self.f.end();
        }
        self.f.lg(P_ENTRY);
        self.f.ls(L_PC);
        // The budget a loop draws on, which the region before this one left in the global.
        self.f.gg(self.ids.poll_counter);
        self.f.ls(L_POLL);
        // The stack pointer has to name a page the guest mapped writable, which is what a kernel's
        // guard page answers and what holds for a thread's own stack as much as for the process's.
        // A stack that ran off the end of its mapping traps here, at region entry, which every
        // guest call and return passes.
        // A sealed region whose body uses the frame also proves the page below the stack pointer,
        // because a frame grows down: every slot the body can name is either in the stack
        // pointer's page or in the one under it, and then no access in the body has to ask again.
        self.f.i32c(self.layout.pte_base as i32);
        self.f.lg(31);
        self.f.i64c(12);
        self.f.op(I64_SHR_U);
        self.f.wrap_i64();
        self.f.op(I32_ADD);
        if self.frame_proof() {
            self.f.lt(L_TI);
            self.f.mem(I32_LOAD8_U, 0, 0);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_AND);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_NE);
            self.f.lg(L_TI);
            self.f.i32c(1);
            self.f.op(I32_SUB);
            self.f.i32c(self.layout.pte_base as i32);
            self.f.op(I32_ADD);
            self.f.mem(I32_LOAD8_U, 0, 0);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_AND);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_NE);
            self.f.op(I32_AND);
        } else {
            self.f.mem(I32_LOAD8_U, 0, 0);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_AND);
            self.f.i32c((pte::LOAD | pte::WRITABLE) as i32);
            self.f.op(I32_NE);
        }
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.i32c(trap::STACK);
        self.f.lg(31);
        self.f.i32c(self.region.blocks[0].addr as i32);
        self.f.call(self.ids.trap);
        self.f.op(UNREACHABLE);
        self.f.end();

        // Where a region that reads the FPCR starts from the shadow, rather than from whatever a
        // region that ran before it left in the global. The code goes in once the body is emitted,
        // and only when the body reads it: most regions never do.
        let fpcr_at = self.f.body.len();

        self.bytes.prologue += self.f.body.len() - prologue_at;
        let structure_at = self.f.body.len();
        self.f.loop_();
        self.open = 1;
        for _ in 0..n {
            self.f.block();
            self.open += 1;
        }
        self.f.lg(L_PC);
        let labels: Vec<u32> = (0..n as u32).collect();
        self.f.br_table(&labels, 0);
        self.bytes.dispatch += self.f.body.len() - structure_at;
        for i in 0..n {
            self.f.end();
            self.open -= 1;
            self.emit_block(i)?;
        }
        self.f.end();
        self.f.op(UNREACHABLE);
        // Everything the body leaves on either side of itself goes in here, by descending offset:
        // an insertion moves every offset above it, so the offsets still to be used have to be the
        // ones below.
        let mut splices: Vec<(usize, Vec<u8>)> = Vec::new();
        if self.fpcr_read {
            let mut load = Func::new(self.ids.ty_region);
            load.i32c(SHADOW_FPCR as i32);
            load.mem(I32_LOAD, 2, 0);
            load.gs(G_FPCR);
            self.bytes.prologue += load.body.len();
            splices.push((fpcr_at, load.body));
        }
        // A region that carries the file in its own locals loads before its first block and writes
        // back at every point the body recorded, which is each place it leaves through.
        if let Some(r) = self.f.regs.filter(|r| r.inline.is_some()) {
            let (reads, writes) = self.file_traffic();
            let mut out = Func::new(self.ids.ty_region);
            out.regs = self.f.regs;
            for &i in &writes {
                out.lg(i);
                out.gs(r.first + i);
            }
            for &at in &self.sync_outs {
                splices.push((at, out.body.clone()));
            }
            // A register the body writes anywhere is written back at every exit, including the
            // exits a path reaches before it has written it: what that path has to write back is
            // the value it came in with, so everything written is carried in as well as read.
            let mut carried: BTreeSet<u32> = reads;
            carried.extend(writes.iter().copied());
            let mut load = Func::new(self.ids.ty_region);
            load.regs = self.f.regs;
            for &i in &carried {
                load.gg(r.first + i);
                load.ls(i);
            }
            self.bytes.prologue += load.body.len();
            splices.push((entry_at, load.body));
        }
        splices.sort_by(|a, b| b.0.cmp(&a.0));
        for (at, bytes) in splices {
            self.f.body.splice(at..at, bytes);
        }
        if self.bytes.report {
            self.report_traffic();
        }
        self.bytes.reg += self.f.reg_bytes;
        self.bytes.scratch += self.f.scratch_bytes;
        self.bytes.other += self.f.other_bytes;
        for (i, n) in self.f.local_bytes.iter().enumerate() {
            self.bytes.by_local[i] += n;
        }
        Ok((self.f, self.handed, self.links, self.next_cell))
    }

    fn emit_block(&mut self, i: usize) -> Result<(), String> {
        let span_at = self.f.trail.len();
        let insns = self.region.blocks[i].insns.clone();
        self.ret_pc = self.region.blocks[i].ret;
        self.block = i;
        let mut next = self.region.blocks[i].addr;
        let n = insns.len();
        let mut k = 0;
        while k < n {
            let (addr, insn) = insns[k];
            next = addr + 4;
            if is_terminator(&insn) {
                if self.layout.trace
                    && (self.layout.trace_from..self.layout.trace_to).contains(&addr)
                {
                    self.emit_trace(addr, true);
                }
                let at = self.f.body.len();
                let nested = self.bytes.exit + self.bytes.poll;
                self.emit_term(addr, insn)?;
                self.bytes.control += (self.f.body.len() - at).saturating_sub(self.bytes.exit + self.bytes.poll - nested);
                if !falls_through(&insn) {
                    return self.close_block(span_at);
                }
                break;
            }
            // A comparison in front of the branch that consumes it: the branch is answered from
            // the operands, and the flag word is written only when a path after the branch reads
            // it. `cmp; b.cond` is then one comparison, not a packed word and a mask.
            if let Some((bc, cond)) = fused_branch(&insns, k) {
                let (bc_addr, bc_insn) = insns[bc];
                let Insn::BCond { offset, .. } = bc_insn else { unreachable!() };
                let t = (bc_addr as i64 + offset) as u64;
                let at = self.f.body.len();
                let name = if self.bytes.report {
                    Some(debug_name(&insn))
                } else {
                    None
                };
                // "Is it zero" is answered by the arithmetic itself, without the flag word and
                // without the two temporaries the carry and overflow formulas need.
                let fast = !self.facts.live_out[i] && (cond == 0 || cond == 1);
                let r = if fast {
                    self.emit_fused_zero(insn, cond == 1)
                } else {
                    self.fuse = Some(cond);
                    self.flags_dead = !self.facts.live_out[i];
                    let r = self.emit_insn(addr, insn);
                    self.fuse = None;
                    self.flags_dead = false;
                    r
                };
                let n_guest = self.f.body.len() - at;
                self.bytes.guest += n_guest;
                if let Some(name) = name {
                    let e = self.bytes.by_insn.entry(name).or_default();
                    e.0 += 1;
                    e.1 += n_guest;
                    self.bytes.n_insns += 1;
                }
                match r {
                    Ok(()) => {}
                    Err(e) if self.layout.allow_undefined => self.refuse_at(addr, e)?,
                    Err(e) => return Err(e),
                }
                let at2 = self.f.body.len();
                let nested = self.bytes.exit + self.bytes.poll;
                self.open_if();
                if t <= bc_addr {
                    self.poll(t);
                }
                self.emit_jump(t);
                self.close_if();
                self.bytes.control +=
                    (self.f.body.len() - at).saturating_sub(self.bytes.exit + self.bytes.poll - nested);
                next = bc_addr + 4;
                break;
            }
            // An instruction the emitter cannot finish costs that instruction, not the region
            // around it: with `allow_undefined` the rest of the block still translates, and the
            // gap is recorded at the address it was raised for.
            let at = self.f.body.len();
            let name = if self.bytes.report {
                Some(debug_name(&insn))
            } else {
                None
            };
            self.flags_dead = self.facts.dead[i][k];
            let r = self.emit_insn(addr, insn);
            self.flags_dead = false;
            let len = self.f.body.len() - at;
            self.bytes.guest += len;
            if let Some(name) = name {
                let e = self.bytes.by_insn.entry(name).or_default();
                e.0 += 1;
                e.1 += len;
                self.bytes.n_insns += 1;
            }
            match r {
                Ok(()) => {}
                Err(e) if self.layout.allow_undefined => self.refuse_at(addr, e)?,
                Err(e) => return Err(e),
            }
            k += 1;
        }
        let n = self.region.blocks.len();
        let falls = i + 1 < n && self.region.blocks[i + 1].addr == next;
        if !falls {
            self.emit_jump(next);
        }
        self.close_block(span_at)
    }

    fn close_block(&mut self, at: usize) -> Result<(), String> {
        self.spans.push((at, self.f.trail.len()));
        Ok(())
    }

    /// How much of the register file's traffic a cache could act on: the accesses themselves, the
    /// writes overwritten inside their own block, and the writes nothing in the region reads again.
    fn report_traffic(&mut self) {
        let trail = &self.f.trail;
        let mut reads = 0usize;
        let mut writes = 0usize;
        for &(k, _) in trail {
            match k {
                0 => reads += 1,
                1 => writes += 1,
                _ => {}
            }
        }
        // A write is dead within its block when the block writes the same register again before
        // reading it, and no exit or host call came between the two.
        let mut dead_in_block = 0usize;
        // The looser bound: no read of that register anywhere later in the region at all.
        let mut dead_in_region = 0usize;
        let mut pending: BTreeMap<u32, usize> = BTreeMap::new();
        for (a, b) in &self.spans {
            pending.clear();
            for p in *a..*b {
                match trail[p] {
                    (0, r) => {
                        pending.remove(&r);
                    }
                    (1, r) => {
                        if pending.insert(r, p).is_some() {
                            dead_in_block += 1;
                        }
                    }
                    _ => pending.clear(),
                }
            }
        }
        for (p, &(k, r)) in trail.iter().enumerate() {
            if k != 1 {
                continue;
            }
            let read_later = trail[p + 1..].iter().any(|&(k, x)| k == 0 && x == r);
            if !read_later {
                dead_in_region += 1;
            }
        }
        self.bytes.traffic.0 += reads as u64;
        self.bytes.traffic.1 += writes as u64;
        self.bytes.traffic.2 += dead_in_block as u64;
        self.bytes.traffic.3 += dead_in_region as u64;
    }

    // ---- value plumbing

    /// One operand of `extr`, as a 64-bit value of the instruction's width: register 31 is the
    /// zero register, not the stack pointer that a bare local read would give.
    fn extr_operand(&mut self, r: u32, sf: bool) {
        if r == 31 {
            self.f.i64c(0);
            return;
        }
        self.f.lg(r);
        if !sf {
            self.f.i64c(0xffff_ffff);
            self.f.op(I64_AND);
        }
    }

    fn get(&mut self, r: u32, sf: bool) {
        if r == 31 {
            if sf {
                self.f.i64c(0);
            } else {
                self.f.i32c(0);
            }
            return;
        }
        self.f.lg(r);
        if !sf {
            let at = self.f.body.len();
            self.f.wrap_i64();
            self.bytes.narrow += self.f.body.len() - at;
        }
    }

    fn set(&mut self, r: u32, sf: bool) {
        if r == 31 {
            self.f.op(DROP);
            return;
        }
        if !sf {
            let at = self.f.body.len();
            self.f.extend_i32_u();
            self.bytes.narrow += self.f.body.len() - at;
        }
        self.f.ls(r);
    }

    /// 31 means SP in the addressing and add/sub-immediate forms.
    fn get_sp(&mut self, r: u32, sf: bool) {
        if r == 31 {
            self.f.lg(31);
        } else {
            self.f.lg(r);
        }
        if !sf {
            self.f.wrap_i64();
        }
    }

    fn set_sp(&mut self, r: u32, sf: bool) {
        if !sf {
            self.f.extend_i32_u();
        }
        if r == 31 {
            self.f.ls(31);
        } else {
            self.f.ls(r);
        }
    }

    /// Stack top is 32-bit; widen to a zero-extended 64-bit value.
    fn to_i64(&mut self, sf: bool) {
        if !sf {
            let at = self.f.body.len();
            self.f.extend_i32_u();
            self.bytes.narrow += self.f.body.len() - at;
        }
    }

    /// Stack top is 64-bit; truncate to the operation width.
    fn mask_w(&mut self, sf: bool) {
        if !sf {
            let at = self.f.body.len();
            self.f.i64c(0xffff_ffff);
            self.f.op(I64_AND);
            self.bytes.narrow += self.f.body.len() - at;
        }
    }

    fn width_mask(&self, sf: bool) -> i64 {
        if sf {
            -1
        } else {
            0xffff_ffff
        }
    }

    fn store_t0(&mut self, rd: u32, sf: bool, is_sp: bool) {
        self.f.lg(L_T0);
        self.mask_w(sf);
        if rd == 31 {
            if is_sp {
                self.f.ls(31);
            } else {
                self.f.op(DROP);
            }
        } else {
            self.f.ls(rd);
        }
    }

    /// Hand the budget a region has left back to the thread before leaving it. The local is what a
    /// backward branch spends, and a region that reaches its end before the budget runs out would
    /// otherwise forget what it spent: a thread that crosses regions often enough - a compiler
    /// walking a graph, a loop with a call in it - would never reach a poll at all, and would hold
    /// the host for as long as it kept working.
    /// Whether this region can prove its own frame: sealed, and with at least one access that the
    /// two pages the entry guard then proves actually cover.
    fn frame_proof(&self) -> bool {
        self.frame.sealed && self.frame_provable() >= FRAME_PROOF_ACCESSES
    }

    /// How many accesses of the body the frame proof would cover.
    fn frame_provable(&self) -> usize {
        let mut n = 0;
        for (i, b) in self.region.blocks.iter().enumerate() {
            let Some(d) = self.frame.deltas[i] else { continue };
            for (_, insn) in &b.insns {
                if let Some((off, width)) = frame_access(insn) {
                    if covered(d, off, width) {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    /// Whether the register an access takes its address from is known to hold an address in the
    /// first memory: the stack pointer, a frame address built from it, or a page the image's own
    /// `adrp` names. The last instruction of the block that writes the register is what decides,
    /// and a chain of two is followed because `adrp` then `add` is how a global is named.
    fn near_base(&self, rn: u32, depth: u32) -> bool {
        if rn == 31 {
            return self.stack_in_first_memory;
        }
        if depth == 0 {
            return false;
        }
        let insns = &self.region.blocks[self.block].insns;
        let mut last: Option<&Insn> = None;
        for (pc, insn) in insns {
            if *pc >= self.cur_pc {
                break;
            }
            if writes_gpr(insn, rn) {
                last = Some(insn);
            }
        }
        match last {
            Some(&Insn::AddSubImm { rd, sub: false, sf: true, shift: 0, rn: base, .. }) if rd == rn => {
                self.near_base(base, depth - 1)
            }
            Some(&Insn::Adrp { rd, imm, .. }) if rd == rn => {
                let at = ((self.cur_pc & !0xfff) as i64).wrapping_add(imm << 12) as u64;
                at < CHUNK_BYTES
            }
            _ => false,
        }
    }

    /// Whether the frame proof covers one access `[base_off, base_off + width)`.
    fn frame_covers(&self, off: i64, width: u64, rn: u32, mode: LsMode) -> bool {
        if rn != 31 || !self.frame.sealed {
            return false;
        }
        let at = match mode {
            LsMode::Unsigned | LsMode::Unscaled | LsMode::PreIndex => off,
            LsMode::PostIndex => 0,
            LsMode::Register => return false,
        };
        self.frame.deltas[self.block].is_some_and(|d| covered(d, at, width))
    }

    fn keep_budget(&mut self) {
        // A region with no backward branch never spends its budget, so what it would hand back is
        // the value it was given: two operations at every exit of every leaf region, for nothing.
        if !self.region_loops {
            return;
        }
        self.f.lg(L_POLL);
        self.f.gs(self.ids.poll_counter);
    }

    fn emit_static_call(&mut self, target: u64, cell: Option<u64>) {
        let Some(cell) = cell else {
            self.emit_return_const(target);
            return;
        };
        self.f.i32c(cell as i32);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.lt(L_TI);
        self.f.op(I32_EQZ);
        self.open_if();
        self.emit_return_const(target);
        self.close_if();

        self.sync_out();
        self.f.mark();
        self.f.lg(L_TI);
        self.f.i32c(BLOCK_MASK as i32);
        self.f.op(I32_AND);
        self.f.lg(L_TI);
        self.f.i32c(BLOCK_BITS as i32);
        self.f.op(I32_SHR_U);
        self.f.i32c(1);
        self.f.op(I32_SUB);
        self.keep_budget();
        self.f.return_call_indirect(self.ids.ty_region, 0);
        self.links.push((cell, target));
    }

    /// Which registers the body read and which it wrote, from the trail of accesses it left.
    fn file_traffic(&self) -> (BTreeSet<u32>, BTreeSet<u32>) {
        let mut reads = BTreeSet::new();
        let mut writes = BTreeSet::new();
        for &(k, r) in &self.f.trail {
            match k {
                0 => reads.insert(r),
                1 => writes.insert(r),
                _ => continue,
            };
        }
        (reads, writes)
    }

    /// Where the file goes back to the module's globals, for a body that carries it in its own
    /// locals: the instructions themselves are spliced in once every write to the file is known.
    fn sync_out(&mut self) {
        if self.f.regs.is_some_and(|r| r.inline.is_some()) {
            self.sync_outs.push(self.f.body.len());
        }
    }

    fn emit_return_const(&mut self, target: u64) {
        self.sync_out();
        self.f.mark();
        self.handed.insert(target);
        let at = self.f.body.len();
        self.keep_budget();
        self.f.i64c(target as i64);
        self.f.op(RETURN);
        self.bytes.exit += self.f.body.len() - at;
    }

    /// The return of an inlined callee: x30 still holds the pc the call site set, so a comparison
    /// against it says whether this `ret` is that call coming back, and the branch is the one the
    /// dispatcher would have made. Anything else - a restored x30, a resume in the middle of the
    /// callee - falls through to the return that leaves the region.
    fn emit_return_inlined(&mut self, r: u32) {
        if r != 30 {
            return;
        }
        let Some(pc) = self.ret_pc else { return };
        if !self.region.index_of.contains_key(&pc) {
            return;
        }
        self.f.mark();
        let at = self.f.body.len();
        self.f.lg(30);
        self.f.i64c(pc as i64);
        self.f.op(I64_EQ);
        self.open_if();
        self.emit_jump(pc);
        self.close_if();
        self.bytes.control += self.f.body.len() - at;
    }

    /// A `br` whose value is one of the blocks of this region is the branch it names, taken inside
    /// wasm: an interpreter's computed goto names one of the handlers this region took in, and the
    /// map says which block of the region that pc is. A value the map does not hold falls through to
    /// the dispatcher, which is where the branch went before there was a map.
    ///
    /// The key is compared whole, so a table rewritten at run time, or a code the guest generated,
    /// can only miss: the branch that is taken is the one the guest's value names.
    fn emit_dispatch(&mut self, r: u32, base: u64, mask: u32) {
        self.f.mark();
        let at = self.f.body.len();
        self.f.lg(r);
        self.f.i64c(2);
        self.f.op(I64_SHR_U);
        self.f.ls(L_T0);
        self.f.lg(L_T0);
        self.f.wrap_i64();
        self.f.i32c(mask as i32);
        self.f.op(I32_AND);
        self.f.i32c(MAP_SHIFT as i32);
        self.f.op(I32_SHL);
        self.f.i32c(base as i32);
        self.f.op(I32_ADD);
        self.f.ls(L_TI);
        // The key is a word, so the comparison is against all of the shifted pc a word holds: a pc
        // whose key is longer reads as the miss the dispatcher answers.
        self.f.lg(L_TI);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.op(I64_EXTEND_I32_U);
        self.f.lg(L_T0);
        self.f.op(I64_EQ);
        self.open_if();
        self.f.lg(L_TI);
        self.f.mem(I32_LOAD, 2, 4);
        self.f.ls(L_PC);
        // The budget a backward branch draws on: a dispatch loop is the one kind of loop that never
        // reaches a branch of its own, and a thread that never hands the host back would keep the
        // machine from switching to another one or delivering a signal.
        self.f.lg(L_POLL);
        self.f.i32c(1);
        self.f.op(I32_SUB);
        self.f.ls(L_POLL);
        self.f.lg(L_POLL);
        self.f.op(I32_EQZ);
        self.open_if();
        self.f.i32c(POLL_QUANTUM);
        self.f.ls(L_POLL);
        self.f.i32c(POLL_QUANTUM);
        self.f.gs(self.ids.poll_counter);
        self.f.call(self.ids.poll);
        self.open_if();
        self.sync_out();
        self.f.i32c(SHADOW_RESUME as i32);
        // The pc itself, not the key the lookup was made with: the host resumes the guest here.
        self.f.lg(r);
        self.f.mem(I64_STORE, 3, 0);
        self.f.i64c(0);
        self.f.op(RETURN);
        self.close_if();
        self.close_if();
        let depth = self.open - 1;
        self.f.br(depth);
        self.close_if();
        self.bytes.control += self.f.body.len() - at;
    }

    /// A `blr`, whose target a register names: no cell can be linked ahead of it, so the target is
    /// looked up in the dispatch table here, the way the dispatcher does, and a slot the table holds
    /// makes the call a tail call into that region rather than a return to the host and a dispatch
    /// back in. A pc no slot names leaves wasm as it did. A `ret` gets no such lookup: every return
    /// site would carry the probe, and that many more bytes cost a program that returns more than it
    /// calls through a pointer.
    /// Four cells of the link arena, rounded up so the 64-bit key of an indirect site starts on an
    /// eight-byte boundary.
    fn alloc_cells(&mut self, cells: usize) -> Option<u64> {
        self.next_cell = (self.next_cell + 3) & !3;
        let room = self.layout.map_top.saturating_sub(self.layout.cell_base);
        let capacity = (room / 4) as usize;
        if self.next_cell + cells > capacity {
            return None;
        }
        let at = self.layout.cell_base + 4 * self.next_cell as u64;
        self.next_cell += cells;
        Some(at)
    }

    /// A call through a register whose last target is remembered where the call site can read it:
    /// a function pointer usually names one function for the whole run, and the hash probe that
    /// finds it costs ten times what comparing against the last answer does. The cell is a cache
    /// and nothing else, so a miss costs one compare and falls into the probe, which fills it.
    fn emit_indirect_cache(&mut self, r: u32, cell: u64) {
        self.f.lg(r);
        self.f.i32c(cell as i32);
        self.f.mem(I64_LOAD, 3, 0);
        self.f.op(I64_EQ);
        self.open_if();
        self.f.i32c(cell as i32 + 8);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.ls(L_TB);
        self.f.lg(L_TB);
        self.f.i32c(BLOCK_MASK as i32);
        self.f.op(I32_AND);
        self.f.lg(L_TB);
        self.f.i32c(BLOCK_BITS as i32);
        self.f.op(I32_SHR_U);
        self.f.i32c(1);
        self.f.op(I32_SUB);
        self.sync_out();
        self.f.mark();
        self.keep_budget();
        self.f.return_call_indirect(self.ids.ty_region, 0);
        self.close_if();
    }

    fn emit_indirect_target(&mut self, r: u32, cell: Option<u64>) {
        let at = self.f.body.len();
        // The tag is the key of the pc plus one, which is never zero, so an empty slot reads zero.
        self.f.lg(r);
        self.f.i64c(2);
        self.f.op(I64_SHR_U);
        self.f.ls(L_T0);
        self.f.lg(L_T0);
        self.f.i64c(1);
        self.f.op(I64_ADD);
        self.f.ls(L_T1);
        // The table moves when the host grows it, so where it is and how wide comes from the words
        // the host writes, once for this branch rather than once a probe step.
        self.f.i32c(TABLE_AT as i32);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.ls(L_TA);
        self.f.i32c(TABLE_AT as i32 + 4);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.ls(L_TB);
        self.f.lg(L_T0);
        self.f.lg(L_TB);
        self.f.op(I64_EXTEND_I32_U);
        self.f.op(I64_AND);
        self.f.wrap_i64();
        self.f.i32c(TABLE_SLOT_SHIFT as i32);
        self.f.op(I32_SHL);
        self.f.lg(L_TA);
        self.f.op(I32_ADD);
        self.f.ls(L_TI);
        self.f.block();
        self.open += 1;
        self.f.loop_();
        self.open += 1;
        self.f.lg(L_TI);
        self.f.mem(I64_LOAD, 3, 8);
        self.f.lg(L_T1);
        self.f.op(I64_EQ);
        // The tag says the slot is this pc's; the payload says a region is there. A slot a pc holds
        // with no region yet is one the host still has to translate for it.
        self.f.lg(L_TI);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.op(I32_EQZ);
        self.f.op(I32_EQZ);
        self.f.op(I32_AND);
        self.open_if();
        // The payload names the block to start at and the table slot to call, in one word.
        self.f.lg(L_TI);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.ls(L_TB);
        if let Some(cell) = cell {
            // What the probe just found, kept where the next call through this register reads it.
            // The host zeroes the arena when it invalidates a translation, and a slot it reuses
            // for another region is a payload this cell no longer matches.
            self.f.i32c(cell as i32);
            self.f.lg(r);
            self.f.mem(I64_STORE, 3, 0);
            self.f.i32c(cell as i32 + 8);
            self.f.lg(L_TB);
            self.f.mem(I32_STORE, 2, 0);
        }
        self.f.lg(L_TB);
        self.f.i32c(BLOCK_MASK as i32);
        self.f.op(I32_AND);
        self.f.lg(L_TB);
        self.f.i32c(BLOCK_BITS as i32);
        self.f.op(I32_SHR_U);
        self.f.i32c(1);
        self.f.op(I32_SUB);
        self.sync_out();
        self.f.mark();
        self.keep_budget();
        self.f.return_call_indirect(self.ids.ty_region, 0);
        self.close_if();
        // An empty slot is a pc no block starts at, which the host translates and dispatches.
        self.f.lg(L_TI);
        self.f.mem(I64_LOAD, 3, 8);
        self.f.op(I64_EQZ);
        self.f.lg(L_TI);
        self.f.mem(I32_LOAD, 2, 0);
        self.f.op(I32_EQZ);
        self.f.op(I32_OR);
        self.open_if();
        // Out of the block around the probe: the `if` and the probe's own `loop` are the two
        // labels inside it.
        self.f.br(2);
        self.close_if();
        // The next slot of the probe, wrapping at the mask the way the dispatcher does.
        self.f.lg(L_TI);
        self.f.lg(L_TA);
        self.f.op(I32_SUB);
        self.f.i32c(TABLE_SLOT_SHIFT as i32);
        self.f.op(I32_SHR_U);
        self.f.i32c(1);
        self.f.op(I32_ADD);
        self.f.lg(L_TB);
        self.f.op(I32_AND);
        self.f.i32c(TABLE_SLOT_SHIFT as i32);
        self.f.op(I32_SHL);
        self.f.lg(L_TA);
        self.f.op(I32_ADD);
        self.f.ls(L_TI);
        self.f.br(0);
        self.f.end();
        self.open -= 1;
        self.f.end();
        self.open -= 1;
        self.bytes.exit += self.f.body.len() - at;
    }

    fn emit_return_reg(&mut self, r: u32) {
        self.sync_out();
        self.f.mark();
        let at = self.f.body.len();
        self.keep_budget();
        if r == 31 {
            self.f.i64c(0);
        } else {
            self.f.lg(r);
        }
        self.f.op(RETURN);
        self.bytes.exit += self.f.body.len() - at;
    }

    fn emit_jump(&mut self, target: u64) {
        if let Some(&idx) = self.region.index_of.get(&target) {
            self.f.i32c(idx as i32);
            self.f.ls(L_PC);
            let depth = self.open - 1;
            self.f.br(depth);
        } else {
            self.exits.branch += 1;
            self.emit_return_const(target);
        }
    }

    fn open_if(&mut self) {
        self.f.op(IF);
        self.f.body.push(0x40);
        self.open += 1;
    }

    fn close_if(&mut self) {
        self.f.end();
        self.open -= 1;
    }

    /// `clock_gettime`, answered without the syscall path. That path costs two microseconds, and
    /// every program with a clock in it - node reads one per event-loop turn - pays it millions of
    /// times. Here the guest names the id and the `timespec` it wants filled, both in the first
    /// chunk, and the host writes the two words: the block after the `svc` is one this region
    /// already holds, so a clock read does not even leave the module. An id or an address the fast
    /// path does not cover falls through to the call, which is where a real errno comes from.
    fn svc_clock(&mut self, addr: u64) {
        if self.ids.clock == 0 {
            return;
        }
        self.f.lg(8);
        self.f.i64c(113);
        self.f.op(I64_EQ);
        self.f.lg(1);
        self.f.i64c(32);
        self.f.op(I64_SHR_U);
        self.f.i64c(0);
        self.f.op(I64_EQ);
        self.f.op(I32_AND);
        // The `timespec` is sixteen bytes, so both of the pages it touches have to be writable: the
        // test is the one every guest store makes, and the host writes the words rather than the
        // guest because a pointer it could not write is a fault the kernel reports, not a trap.
        self.pte_byte(1, 0);
        self.pte_byte(1, 15);
        self.f.op(I32_AND);
        self.f.i32c(pte::STORE as i32);
        self.f.op(I32_AND);
        self.f.i32c(pte::STORE as i32);
        self.f.op(I32_EQ);
        self.f.op(I32_AND);
        self.open_if();
        self.f.lg(0);
        self.f.wrap_i64();
        self.f.lg(1);
        self.f.wrap_i64();
        self.f.call(self.ids.clock);
        self.f.ls(L_TI);
        self.f.lg(L_TI);
        self.f.op(I32_EQZ);
        self.open_if();
        self.f.i64c(0);
        self.f.ls(0);
        self.emit_jump(addr + 4);
        self.close_if();
        self.close_if();
    }

    /// Give the host a chance to take the CPU back. Only a backward branch can be reached; the jump
    /// target it names is where the host resumes, and it is a block start because a branch is where
    /// the control flow graph splits. Leaving by returning a pc is the same exit a syscall takes, so
    /// the host answers it with a pc of its own choosing.
    fn poll(&mut self, target: u64) {
        // The run stops here and the host resumes at the target, which the dispatcher is then given.
        self.exits.poll += 1;
        self.f.mark();
        self.handed.insert(target);
        let poll_at = self.f.body.len();
        self.f.lg(L_POLL);
        self.f.i32c(1);
        self.f.op(I32_SUB);
        self.f.ls(L_POLL);
        self.f.lg(L_POLL);
        self.f.op(I32_EQZ);
        self.open_if();
        // Refilled before the call, so a region the host resumes after this one starts with a
        // budget of its own rather than an exhausted one.
        self.f.i32c(POLL_QUANTUM);
        self.f.ls(L_POLL);
        self.f.i32c(POLL_QUANTUM);
        self.f.gs(self.ids.poll_counter);
        self.f.call(self.ids.poll);
        self.open_if();
        self.sync_out();
        // The run stops here, and the host resumes at the target: a pc of zero is what says the
        // guest is not simply jumping there, and the resume address is where it goes either way.
        self.f.i32c(SHADOW_RESUME as i32);
        self.f.i64c(target as i64);
        self.f.mem(I64_STORE, 3, 0);
        self.f.i64c(0);
        self.f.op(RETURN);
        self.bytes.poll += self.f.body.len() - poll_at;
        self.close_if();
        self.close_if();
    }

    fn emit_term(&mut self, addr: u64, insn: Insn) -> Result<(), String> {
        match insn {
            Insn::B { offset } => {
                let t = (addr as i64 + offset) as u64;
                if t <= addr {
                    self.poll(t);
                }
                self.emit_jump(t)
            }
            Insn::Bl { offset } => {
                let t = (addr as i64 + offset) as u64;
                self.exits.call += 1;
                // The return address keeps its dispatch slot even when the call is a branch: a `ret`
                // whose x30 is not the one this site pushed has to reach it through the dispatcher.
                self.handed.insert(addr + 4);
                self.f.i64c((addr + 4) as i64);
                self.f.ls(30);
                // The callee is a block of this region, and it was this site that put it here: the
                // call is the jump, and the callee's `ret` is the jump back. Nothing leaves wasm
                // and no register moves.
                let mine = self
                    .region
                    .index_of
                    .get(&t)
                    .is_some_and(|&i| self.region.blocks[i].ret == Some(addr + 4));
                if mine && self.region.index_of.contains_key(&(addr + 4)) {
                    self.emit_jump(t);
                    return Ok(());
                }
                let room = self.layout.map_top.saturating_sub(self.layout.cell_base);
                let capacity = (room / 4) as usize;
                let cell = if self.next_cell < capacity {
                    let cell = self.layout.cell_base + 4 * self.next_cell as u64;
                    self.next_cell += 1;
                    Some(cell)
                } else {
                    None
                };
                self.emit_static_call(t, cell);
            }
            Insn::BCond { cond, offset } => {
                let t = (addr as i64 + offset) as u64;
                self.push_cond(cond);
                self.open_if();
                if t <= addr {
                    self.poll(t);
                }
                self.emit_jump(t);
                self.close_if();
            }
            Insn::Cbz { sf, nonzero, rt, offset } => {
                let t = (addr as i64 + offset) as u64;
                self.get(rt, sf);
                self.f.op(if sf { I64_EQZ } else { I32_EQZ });
                if nonzero {
                    self.f.op(I32_EQZ);
                }
                self.open_if();
                if t <= addr {
                    self.poll(t);
                }
                self.emit_jump(t);
                self.close_if();
            }
            Insn::Tbz { nonzero, bit, rt, offset } => {
                let t = (addr as i64 + offset) as u64;
                self.f.lg(rt);
                self.f.i64c(bit as i64);
                self.f.op(I64_SHR_U);
                self.f.i64c(1);
                self.f.op(I64_AND);
                self.f.i64c(0);
                self.f.op(I64_NE);
                if !nonzero {
                    self.f.op(I32_EQZ);
                }
                self.open_if();
                if t <= addr {
                    self.poll(t);
                }
                self.emit_jump(t);
                self.close_if();
            }
            Insn::Br { rn } | Insn::Ret { rn } => {
                self.exits.ret += 1;
                self.emit_return_inlined(rn);
                if let Insn::Br { .. } = insn {
                    if let Some(&(base, mask)) = self.region.maps.get(&addr) {
                        self.emit_dispatch(rn, base, mask);
                    }
                }
                self.emit_return_reg(rn)
            }
            Insn::Blr { rn } => {
                self.exits.call += 1;
                self.handed.insert(addr + 4);
                self.f.i64c((addr + 4) as i64);
                self.f.ls(30);
                match self.alloc_cells(4) {
                    Some(cell) => {
                        self.emit_indirect_cache(rn, cell);
                        self.emit_indirect_target(rn, Some(cell));
                    }
                    None => self.emit_indirect_target(rn, None),
                }
                self.emit_return_reg(rn);
            }
            Insn::Svc => {
                // The host resumes the process at the instruction after the call.
                self.exits.syscall += 1;
                self.f.mark();
                self.handed.insert(addr + 4);
                self.svc_clock(addr);
                // The host side reports which instruction called it, which is how a failing
                // syscall is traced back to the guest code that asked for it.
                self.f.i32c(SHADOW_PC as i32);
                self.f.i64c(addr as i64);
                self.f.mem(I64_STORE, 3, 0);
                self.f.i32c(SHADOW_RESUME as i32);
                self.f.i64c((addr + 4) as i64);
                self.f.mem(I64_STORE, 3, 0);
                self.f.lg(8);
                self.f.wrap_i64();
                for i in 0..6u32 {
                    self.f.lg(i);
                }
                self.f.call(self.ids.syscall);
                self.f.ls(L_TI);
                self.f.ls(L_T0);
                self.f.lg(L_TI);
                self.open_if();
                self.sync_out();
                // A region that returns a zero next pc is what stops the run loop, and the host
                // resumes this process with x0 holding the syscall's answer.
                self.f.i64c(0);
                self.f.op(RETURN);
                self.close_if();
                if self.f.body.last() == Some(&UNREACHABLE) {}
                self.f.lg(L_T0);
                self.f.ls(0);
            }
            _ => return Err(format!("not a terminator at 0x{addr:x}")),
        }
        Ok(())
    }

    // ---- condition codes

    fn cond_bit(&mut self, mask: i64) {
        self.f.lg(32);
        self.f.i64c(mask);
        self.f.op(I64_AND);
        self.f.i64c(0);
        self.f.op(I64_NE);
    }

    fn push_cond(&mut self, cond: u32) {
        match cond {
            0 => self.cond_bit(4),
            1 => {
                self.cond_bit(4);
                self.f.op(I32_EQZ);
            }
            2 => self.cond_bit(2),
            3 => {
                self.cond_bit(2);
                self.f.op(I32_EQZ);
            }
            4 => self.cond_bit(8),
            5 => {
                self.cond_bit(8);
                self.f.op(I32_EQZ);
            }
            6 => self.cond_bit(1),
            7 => {
                self.cond_bit(1);
                self.f.op(I32_EQZ);
            }
            8 => {
                self.cond_bit(2);
                self.cond_bit(4);
                self.f.op(I32_EQZ);
                self.f.op(I32_AND);
            }
            9 => {
                self.cond_bit(2);
                self.f.op(I32_EQZ);
                self.cond_bit(4);
                self.f.op(I32_OR);
            }
            10 => {
                self.cond_bit(8);
                self.cond_bit(1);
                self.f.op(I32_EQ);
            }
            11 => {
                self.cond_bit(8);
                self.cond_bit(1);
                self.f.op(I32_EQ);
                self.f.op(I32_EQZ);
            }
            12 => {
                self.cond_bit(8);
                self.cond_bit(1);
                self.f.op(I32_EQ);
                self.cond_bit(4);
                self.f.op(I32_EQZ);
                self.f.op(I32_AND);
            }
            13 => {
                self.cond_bit(8);
                self.cond_bit(1);
                self.f.op(I32_EQ);
                self.f.op(I32_EQZ);
                self.cond_bit(4);
                self.f.op(I32_OR);
            }
            _ => {
                self.f.i32c(1);
            }
        }
    }

    // ---- flags: packed as N<<3 | Z<<2 | C<<1 | V
    //
    // T0 holds the result masked to the operation width, T1 the first operand, T2 the second, both
    // zero-extended. Unsigned comparisons on zero-extended values are the width's comparisons.

    fn flags_zd(&mut self, sf: bool) {
        let shift = if sf { 63 } else { 31 };
        // N
        self.f.lg(L_T0);
        self.f.i64c(shift);
        self.f.op(I64_SHR_U);
        self.f.i64c(1);
        self.f.op(I64_AND);
        self.f.i64c(3);
        self.f.op(I64_SHL);
        // Z
        self.f.lg(L_T0);
        self.f.op(I64_EQZ);
        self.f.op(I64_EXTEND_I32_U);
        self.f.i64c(2);
        self.f.op(I64_SHL);
        self.f.op(I64_OR);
    }

    fn flags_addsub(&mut self, sf: bool, sub: bool) {
        let shift = if sf { 63 } else { 31 };
        if self.flags_dead {
            if let Some(cond) = self.fuse {
                self.push_cond_flags(cond, if sub { FlagOp::Sub } else { FlagOp::Add }, sf);
            }
            return;
        }
        self.flags_zd(sf);
        // C
        if sub {
            self.f.lg(L_T1);
            self.f.lg(L_T2);
            self.f.op(I64_GE_U);
        } else {
            self.f.lg(L_T0);
            self.f.lg(L_T1);
            self.f.op(I64_LT_U);
        }
        self.f.op(I64_EXTEND_I32_U);
        self.f.i64c(1);
        self.f.op(I64_SHL);
        self.f.op(I64_OR);
        // V
        if sub {
            self.f.lg(L_T1);
            self.f.lg(L_T2);
            self.f.op(I64_XOR);
            self.f.lg(L_T1);
            self.f.lg(L_T0);
            self.f.op(I64_XOR);
            self.f.op(I64_AND);
        } else {
            self.f.lg(L_T1);
            self.f.lg(L_T0);
            self.f.op(I64_XOR);
            self.f.lg(L_T2);
            self.f.lg(L_T0);
            self.f.op(I64_XOR);
            self.f.op(I64_AND);
        }
        self.f.i64c(shift);
        self.f.op(I64_SHR_U);
        self.f.i64c(1);
        self.f.op(I64_AND);
        self.f.op(I64_OR);
        self.f.ls(32);
        if let Some(cond) = self.fuse {
            self.push_cond_flags(cond, if sub { FlagOp::Sub } else { FlagOp::Add }, sf);
        }
    }

    fn flags_logic(&mut self, sf: bool) {
        if self.flags_dead {
            if let Some(cond) = self.fuse {
                self.push_cond_flags(cond, FlagOp::Logic, sf);
            }
            return;
        }
        self.flags_zd(sf);
        self.f.ls(32);
        if let Some(cond) = self.fuse {
            self.push_cond_flags(cond, FlagOp::Logic, sf);
        }
    }

    // ---- flags answered from the operands, in the registers the instruction already filled
    //
    // A compare leaves its two operands in T1 and T2 and its result in T0, and the packed flag
    // word is only a place to put the four bits for whatever asks later. When what asks is the
    // branch the instruction sits in front of, the branch can be answered from those three values
    // and the word is never written: `cmp x0, #1; b.ne` is then `T0 == 0` and nothing else.

    fn push_flag_n(&mut self, sf: bool) {
        // T0 is masked to the operation's width, so the sign is bit 63 of the value or bit 31 of
        // the same value wrapped: testing the wrapped word always would read the wrong bit of a
        // 64-bit result whose low half happens to be positive.
        self.f.lg(L_T0);
        if sf {
            self.f.i64c(0);
            self.f.op(I64_LT_S);
        } else {
            self.f.wrap_i64();
            self.f.i32c(0);
            self.f.op(I32_LT_S);
        }
    }

    fn push_flag_z(&mut self) {
        self.f.lg(L_T0);
        self.f.op(I64_EQZ);
    }

    fn push_flag_c(&mut self, op: FlagOp, sf: bool) {
        match op {
            FlagOp::Logic => {
                self.f.i32c(0);
                return;
            }
            FlagOp::Sub => {
                self.f.lg(L_T1);
                self.f.lg(L_T2);
                self.f.op(I64_GE_U);
            }
            FlagOp::Add => {
                self.f.lg(L_T0);
                self.f.lg(L_T1);
                self.f.op(I64_LT_U);
            }
        }
        let _ = sf;
    }

    fn push_flag_v(&mut self, op: FlagOp, sf: bool) {
        match op {
            FlagOp::Logic => {
                self.f.i32c(0);
                return;
            }
            FlagOp::Sub => {
                self.f.lg(L_T1);
                self.f.lg(L_T2);
                self.f.op(I64_XOR);
                self.f.lg(L_T1);
                self.f.lg(L_T0);
                self.f.op(I64_XOR);
                self.f.op(I64_AND);
            }
            FlagOp::Add => {
                self.f.lg(L_T1);
                self.f.lg(L_T0);
                self.f.op(I64_XOR);
                self.f.lg(L_T2);
                self.f.lg(L_T0);
                self.f.op(I64_XOR);
                self.f.op(I64_AND);
            }
        }
        if sf {
            self.f.i64c(0);
            self.f.op(I64_LT_S);
        } else {
            self.f.wrap_i64();
            self.f.i32c(0);
            self.f.op(I32_LT_S);
        }
    }

    /// The branch's condition, as an i32 on the stack, from the T0/T1/T2 the compare left.
    fn push_cond_flags(&mut self, cond: u32, op: FlagOp, sf: bool) {
        match cond {
            0 => self.push_flag_z(),
            1 => {
                self.push_flag_z();
                self.f.op(I32_EQZ);
            }
            2 => self.push_flag_c(op, sf),
            3 => {
                self.push_flag_c(op, sf);
                self.f.op(I32_EQZ);
            }
            4 => self.push_flag_n(sf),
            5 => {
                self.push_flag_n(sf);
                self.f.op(I32_EQZ);
            }
            6 => self.push_flag_v(op, sf),
            7 => {
                self.push_flag_v(op, sf);
                self.f.op(I32_EQZ);
            }
            8 => {
                self.push_flag_c(op, sf);
                self.push_flag_z();
                self.f.op(I32_EQZ);
                self.f.op(I32_AND);
            }
            9 => {
                self.push_flag_c(op, sf);
                self.f.op(I32_EQZ);
                self.push_flag_z();
                self.f.op(I32_OR);
            }
            10 => {
                self.push_flag_n(sf);
                self.push_flag_v(op, sf);
                self.f.op(I32_EQ);
            }
            11 => {
                self.push_flag_n(sf);
                self.push_flag_v(op, sf);
                self.f.op(I32_EQ);
                self.f.op(I32_EQZ);
            }
            12 => {
                self.push_flag_n(sf);
                self.push_flag_v(op, sf);
                self.f.op(I32_EQ);
                self.push_flag_z();
                self.f.op(I32_EQZ);
                self.f.op(I32_AND);
            }
            13 => {
                self.push_flag_n(sf);
                self.push_flag_v(op, sf);
                self.f.op(I32_EQ);
                self.f.op(I32_EQZ);
                self.push_flag_z();
                self.f.op(I32_OR);
            }
            _ => {
                self.f.i32c(1);
            }
        }
    }

    /// a and b into T1/T2 as zero-extended i64, result into T0 masked to width.
    fn addsub_into_t0(&mut self, sf: bool, sub: bool) {
        self.f.lg(L_T1);
        self.f.lg(L_T2);
        self.f.op(if sub { I64_SUB } else { I64_ADD });
        self.mask_w(sf);
        self.f.ls(L_T0);
    }

    /// The arithmetic of a flag-setting instruction whose flags the branch after it reads as "is
    /// the result zero", which is what a loop counter and every `cmp` in front of `b.eq`/`b.ne`
    /// asks: one computation, one store, one test, and the flag word never touched. This is the
    /// shape the emitter spends most of its flag bytes on, so it is answered without the three
    /// temporaries the general flag formulas need.
    fn emit_fused_zero(&mut self, insn: Insn, ne: bool) -> Result<(), String> {
        match insn {
            Insn::AddSubImm { sf, sub, setflags: true, shift, imm, rn, rd } => {
                let imm = if shift == 1 { imm << 12 } else { imm };
                let imm = imm & if sf { u64::MAX } else { 0xffff_ffff };
                self.get_sp(rn, sf);
                self.to_i64(sf);
                self.f.i64c(imm as i64);
                self.f.op(if sub { I64_SUB } else { I64_ADD });
            }
            Insn::AddSubReg { sf, sub, setflags: true, shift, amount, rm, rn, rd } => {
                self.get(rn, sf);
                self.to_i64(sf);
                self.push_shifted(rm, shift, amount, sf);
                self.to_i64(sf);
                self.f.op(if sub { I64_SUB } else { I64_ADD });
            }
            Insn::AddSubExt { sf, sub, setflags: true, extend, amount, rm, rn, rd } => {
                self.get_sp(rn, sf);
                self.to_i64(sf);
                self.push_extended(rm, extend);
                if amount != 0 {
                    self.f.i64c(amount as i64);
                    self.f.op(I64_SHL);
                }
                self.f.op(if sub { I64_SUB } else { I64_ADD });
            }
            Insn::LogicalImm { sf, opc: 3, imm, rn, rd } => {
                self.get(rn, sf);
                self.push_imm(imm, sf);
                self.f.op(if sf { I64_AND } else { I32_AND });
                self.to_i64(sf);
                return self.fused_zero_tail(sf, rd, ne);
            }
            Insn::LogicalReg { sf, opc: 3, invert, shift, amount, rm, rn, rd } => {
                self.get(rn, sf);
                self.push_shifted(rm, shift, amount, sf);
                if invert {
                    self.push_imm(self.width_mask(sf) as u64, sf);
                    self.f.op(if sf { I64_XOR } else { I32_XOR });
                }
                self.f.op(if sf { I64_AND } else { I32_AND });
                self.to_i64(sf);
                return self.fused_zero_tail(sf, rd, ne);
            }
            _ => return Err(format!("not a fused comparison at 0x{:x}", self.cur_pc)),
        }
        // The width is applied once here, so what the register file keeps is the zero-extended
        // value every other write keeps, and the test and the store read the same local.
        let (sf, rd) = match insn {
            Insn::AddSubImm { sf, rd, .. }
            | Insn::AddSubReg { sf, rd, .. }
            | Insn::AddSubExt { sf, rd, .. } => (sf, rd),
            _ => unreachable!(),
        };
        self.mask_w(sf);
        self.fused_zero_tail(sf, rd, ne)
    }

    fn fused_zero_tail(&mut self, _sf: bool, rd: u32, ne: bool) -> Result<(), String> {
        // Nothing to keep in a temporary: the result the register file must hold is the same value
        // the branch tests, so a destination that is not XZR reads it back from where it was just
        // written. `cmp`, which has no destination at all, tests it in place.
        if rd != 31 {
            self.f.ls(rd);
            self.f.lg(rd);
        }
        self.f.op(I64_EQZ);
        if ne {
            self.f.op(I32_EQZ);
        }
        Ok(())
    }

    // ---- shifts and extensions

    fn push_shifted(&mut self, r: u32, shift: Shift, amount: u32, sf: bool) {
        self.get(r, sf);
        if amount % if sf { 64 } else { 32 } == 0 {
            return;
        }
        self.push_imm(amount as u64, sf);
        self.f.op(match (shift, sf) {
            (Shift::Lsl, true) => I64_SHL,
            (Shift::Lsr, true) => I64_SHR_U,
            (Shift::Asr, true) => I64_SHR_S,
            (Shift::Ror, true) => I64_ROTR,
            (Shift::Lsl, false) => I32_SHL,
            (Shift::Lsr, false) => I32_SHR_U,
            (Shift::Asr, false) => I32_SHR_S,
            (Shift::Ror, false) => I32_ROTR,
        });
    }

    /// Extended register operand, always as a 64-bit value.
    fn push_extended(&mut self, r: u32, ext: Extend) {
        match ext {
            Extend::Uxtb | Extend::Uxth => {
                self.get(r, false);
                self.f.i32c(if ext == Extend::Uxtb { 0xff } else { 0xffff });
                self.f.op(I32_AND);
                self.f.op(I64_EXTEND_I32_U);
            }
            Extend::Uxtw => {
                self.get(r, false);
                self.f.op(I64_EXTEND_I32_U);
            }
            Extend::Uxtx | Extend::Sxtx => {
                if r == 31 {
                    self.f.i64c(0);
                } else {
                    self.f.lg(r);
                }
            }
            Extend::Sxtb | Extend::Sxth => {
                self.get(r, false);
                let sh = if ext == Extend::Sxtb { 24 } else { 16 };
                self.f.i32c(sh);
                self.f.op(I32_SHL);
                self.f.i32c(sh);
                self.f.op(I32_SHR_S);
                self.f.op(I64_EXTEND_I32_S);
            }
            Extend::Sxtw => {
                self.get(r, false);
                self.f.op(I64_EXTEND_I32_S);
            }
        }
    }

    // ---- memory

    fn addr_base_off(&mut self, base: u32, offset: i64) {
        if base == 31 {
            self.f.lg(31);
        } else {
            self.f.lg(base);
        }
        if offset != 0 {
            self.f.i64c(offset);
            self.f.op(I64_ADD);
        }
        self.f.ls(L_T1);
    }

    fn addr_base_reg(&mut self, base: u32, rm: u32, option: u32, scaled: bool, size: u32) {
        if base == 31 {
            self.f.lg(31);
        } else {
            self.f.lg(base);
        }
        let ext = match option & 7 {
            0 => Extend::Uxtb,
            1 => Extend::Uxth,
            2 => Extend::Uxtw,
            3 => Extend::Uxtx,
            4 => Extend::Sxtb,
            5 => Extend::Sxth,
            6 => Extend::Sxtw,
            _ => Extend::Sxtx,
        };
        self.push_extended(rm, ext);
        if scaled && size > 0 {
            self.f.i64c(size as i64);
            self.f.op(I64_SHL);
        }
        self.f.op(I64_ADD);
        self.f.ls(L_T1);
    }

    fn check_byte(&mut self, addr: u32, size: u64) {
        if !self.layout.bounds_check {
            return;
        }
        self.f.lg(addr);
        self.f.i64c((self.layout.mem_size - size) as i64);
        self.f.op(I64_GT_U);
        self.open_if();
        self.f.i32c(trap::RANGE);
        self.f.lg(addr);
        self.f.i32c(self.cur_pc as i32);
        self.f.call(self.ids.trap);
        self.f.op(UNREACHABLE);
        self.close_if();
    }

    /// Whether the guest is allowed to touch `size` bytes at `addr` at all, which is what a page's
    /// bits say: a load needs the page mapped and a store needs it writable as well. The check is
    /// always emitted. A program's correctness depends on the fault rather than on its speed, and
    /// an access to the engine's own pages - the register shadow, the page table, the dispatch
    /// table - is a wild pointer that has to stop instead of landing.
    /// `range` says whether the address still has to be compared against the memory's size. Past
    /// the first chunk nothing has to: the chunk test that chose this path already proved the
    /// address is below 4 GiB, and a machine with more than one chunk has more than 4 GiB of memory
    /// by definition, so the comparison can never be true. Below the first chunk it is the only
    /// thing that catches a 64-bit address wrapping through the 32-bit offset it becomes.
    fn check_access(&mut self, addr: u32, size: u64, write: bool, range: bool) {
        // The frame proof: the region's entry checked the pages this access is in, and nothing
        // since then can have changed them.
        if self.proved {
            return;
        }
        if range {
            self.check_byte(addr, size);
        }
        // The load of the first page and the load of the last byte are combined rather than
        // tested one after the other, so an access that stays inside a page costs one branch.
        self.pte_byte(addr, 0);
        if size > 1 {
            self.pte_byte(addr, (size - 1) as i64);
            self.f.op(I32_AND);
        }
        let need = if write { pte::STORE as i32 } else { pte::LOAD as i32 };
        self.f.i32c(need);
        self.f.op(I32_AND);
        // Every bit of `need` has to be there: a page that is mapped but read-only has one of them.
        self.f.i32c(need);
        self.f.op(I32_NE);
        self.open_if();
        self.f.i32c(if write { trap::WRITE } else { trap::READ });
        self.f.lg(addr);
        self.f.i32c(self.cur_pc as i32);
        self.f.call(self.ids.trap);
        self.f.op(UNREACHABLE);
        self.close_if();
    }

    /// The page table byte of the page `off` bytes past `addr`, on the stack as an i32.
    fn pte_byte(&mut self, addr: u32, off: i64) {
        self.f.lg(addr);
        if off != 0 {
            self.f.i64c(off);
            self.f.op(I64_ADD);
        }
        self.f.wrap_i64();
        self.f.i32c(12);
        self.f.op(I32_SHR_U);
        self.f.i32c(self.layout.pte_base as i32);
        self.f.op(I32_ADD);
        self.f.mem(I32_LOAD8_U, 0, 0);
    }


    // ---- SIMD and floating point

    fn getv(&mut self, r: u32) {
        self.f.lg(NVEC0 + r);
    }

    fn setv(&mut self, r: u32) {
        if self.narrow {
            // The 64-bit forms write the low half only. Guest code reads the register whole, so the
            // upper half has to be zero rather than whatever the operation left there.
            self.f.ls(L_V3);
            self.f.lg(L_V3);
            self.f.v128c([
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0,
            ]);
            self.f.simd(simd::V128_AND);
        }
        self.f.ls(NVEC0 + r);
    }

    /// The scalar in lane 0 of an FP register, as the wasm value of its own width.
    /// What a comparison of two FP scalars leaves in the flags: unordered is C and V set, greater
    /// is C, and equal is Z and C, packed the way the integer flags are.
    fn fp_compare_flags(&mut self, rn: u32, rm: u32, zero: bool, double: bool) {
        // An unordered comparison is the one outcome no ordinary comparison reports, and it has its
        // own NZCV: C and V set, which is what everything downstream tests.
        self.fp_is_nan(rn, double);
        if zero {
            self.f.i32c(0);
        } else {
            self.fp_is_nan(rm, double);
        }
        self.f.op(I32_OR);
        self.f.op(IF);
        self.f.body.push(I32);
        self.f.i32c(3);
        self.f.op(ELSE);
        self.fp_get(rn, double);
        self.fp_other(rm, zero, double);
        self.f.op(if double { F64_GT } else { F32_GT });
        self.f.op(IF);
        self.f.body.push(I32);
        self.f.i32c(2);
        self.f.op(ELSE);
        self.fp_get(rn, double);
        self.fp_other(rm, zero, double);
        self.f.op(if double { F64_EQ } else { F32_EQ });
        self.f.op(IF);
        self.f.body.push(I32);
        self.f.i32c(6);
        self.f.op(ELSE);
        self.f.i32c(8);
        self.f.end();
        self.f.end();
        self.f.end();
        self.f.op(I64_EXTEND_I32_U);
        self.f.ls(32);
    }

    // ---- the FPCR

    /// RMode, numbered the way the architecture numbers it: 0 nearest, 1 towards +inf, 2 towards
    /// -inf, 3 towards zero.
    fn fpcr_rmode(&mut self) {
        self.fpcr_read = true;
        self.f.gg(G_FPCR);
        self.f.i32c(FPCR_RMODE_SHIFT as i32);
        self.f.op(I32_SHR_U);
        self.f.i32c(3);
        self.f.op(I32_AND);
    }

    /// Whether the FPCR holds any of `mask`'s bits.
    fn fpcr_flag(&mut self, mask: u32) {
        self.fpcr_read = true;
        self.f.gg(G_FPCR);
        self.f.i32c(mask as i32);
        self.f.op(I32_AND);
    }

    fn round_op(&mut self, simd: bool, op: u32) {
        if simd {
            self.f.simd(op);
        } else {
            self.f.op(op as u8);
        }
    }

    /// The value on the stack, rounded to an integral one in the mode FPCR names. `ops` are the
    /// wasm operators for nearest, towards +inf, towards -inf and towards zero, in RMode order.
    fn fpcr_round(&mut self, ty: u8, tmp: u32, simd: bool, ops: [u32; 4]) {
        self.f.ls(tmp);
        for m in 1..4 {
            self.fpcr_rmode();
            self.f.i32c(m);
            self.f.op(I32_EQ);
            self.f.op(IF);
            self.f.body.push(ty);
            self.f.lg(tmp);
            self.round_op(simd, ops[m as usize]);
            self.f.op(ELSE);
        }
        self.f.lg(tmp);
        self.round_op(simd, ops[0]);
        for _ in 1..4 {
            self.f.end();
        }
    }

    /// FZ applied to a scalar: a denormal becomes a zero that keeps its sign, which is what the
    /// arithmetic then adds, multiplies or divides with.
    fn fp_flush(&mut self, double: bool) {
        let ty = if double { F64 } else { F32 };
        let tmp = if double { L_F0 } else { L_S0 };
        let min_normal = min_normal(double);
        self.f.ls(tmp);
        self.fpcr_flag(FPCR_FZ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.lg(tmp);
        self.f.op(if double { F64_ABS } else { F32_ABS });
        self.fp_const(min_normal, double);
        self.f.op(if double { F64_LT } else { F32_LT });
        self.f.op(IF);
        self.f.body.push(ty);
        self.fp_const(0, double);
        self.f.lg(tmp);
        self.f.op(if double { F64_COPYSIGN } else { F32_COPYSIGN });
        self.f.op(ELSE);
        self.f.lg(tmp);
        self.f.end();
        self.f.ls(tmp);
        self.f.end();
        self.f.lg(tmp);
    }

    /// An operand of an FP operation, which FZ may have flushed to zero.
    fn fp_arg(&mut self, r: u32, double: bool, flush: bool) {
        self.fp_get(r, double);
        if flush {
            self.fp_flush(double);
        }
    }

    /// What FZ and DN do to a result: a denormal is flushed and a NaN becomes the default one,
    /// which is a quiet NaN with no payload. Both tests sit behind one read of the two bits, so a
    /// guest that leaves FPCR alone pays a compare and a branch per operation rather than a flush.
    fn fp_fixup(&mut self, double: bool) {
        let ty = if double { F64 } else { F32 };
        let tmp = if double { L_F0 } else { L_S0 };
        let default_nan = default_nan(double);
        self.f.ls(tmp);
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.lg(tmp);
        self.fp_flush(double);
        self.f.ls(tmp);
        self.fpcr_flag(FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.lg(tmp);
        self.f.lg(tmp);
        self.f.op(if double { F64_NE } else { F32_NE });
        self.f.op(IF);
        self.f.body.push(ty);
        self.fp_const(default_nan, double);
        self.f.op(ELSE);
        self.f.lg(tmp);
        self.f.end();
        self.f.ls(tmp);
        self.f.end();
        self.f.end();
        self.f.lg(tmp);
    }

    /// One binary FP operation, with the flushing path emitted only where FPCR asks for it.
    fn fp_binary(&mut self, rn: u32, rm: u32, double: bool, op: u32, post: &[u32]) {
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(if double { F64 } else { F32 });
        self.fp_operands(rn, rm, None, double, op, post, true);
        self.f.op(ELSE);
        self.fp_operands(rn, rm, None, double, op, post, false);
        self.f.end();
    }

    /// All four fused forms are the accumulator plus the product with a sign each: bit 21 negates
    /// the product, bit 15 subtracts the sum, so FMSUB is `Va - Vn*Vm` and FNMSUB is `-Va + Vn*Vm`.
    /// The accumulator goes on the stack first because that is the NaN a result of two carries, as
    /// the hardware reports it.
    fn fp_fused(
        &mut self,
        rn: u32,
        rm: u32,
        ra: u32,
        double: bool,
        negate_product: bool,
        subtract: bool,
        flush: bool,
    ) {
        self.fp_arg(ra, double, flush);
        if negate_product {
            self.f.op(if double { F64_NEG } else { F32_NEG });
        }
        self.fp_arg(rn, double, flush);
        self.fp_arg(rm, double, flush);
        self.f.op(if double { F64_MUL } else { F32_MUL });
        if negate_product != subtract {
            self.f.op(if double { F64_NEG } else { F32_NEG });
        }
        self.f.op(if double { F64_ADD } else { F32_ADD });
        if flush {
            self.fp_fixup(double);
        }
    }

    fn fp_operands(
        &mut self,
        rn: u32,
        rm: u32,
        ra: Option<u32>,
        double: bool,
        op: u32,
        post: &[u32],
        flush: bool,
    ) {
        if let Some(ra) = ra {
            self.fp_arg(ra, double, flush);
        }
        self.fp_arg(rn, double, flush);
        self.fp_arg(rm, double, flush);
        self.f.op(op as u8);
        for &p in post {
            self.f.op(p as u8);
        }
        if flush {
            self.fp_fixup(double);
        }
    }

    /// FZ and DN applied to a vector of `double`-wide lanes or of singles: a denormal lane becomes
    /// a zero of its own sign and a NaN lane the default NaN.
    fn vec_fixup(&mut self, double: bool) {
        self.f.ls(L_V0);
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(V128);
        self.vec_denormal(double);
        self.f.ls(L_V0);
        self.fpcr_flag(FPCR_DN);
        self.f.op(IF);
        self.f.body.push(V128);
        self.vec_default_nan(double);
        self.f.op(ELSE);
        self.f.lg(L_V0);
        self.f.end();
        self.f.op(ELSE);
        self.f.lg(L_V0);
        self.f.end();
    }

    /// The vector in `L_V0` with a denormal lane turned into a zero of the same sign, if FZ asks.
    fn vec_denormal(&mut self, double: bool) {
        self.fpcr_flag(FPCR_FZ);
        self.f.op(IF);
        self.f.body.push(V128);
        self.f.lg(L_V0);
        self.f.v128c(sign_mask(double));
        self.f.simd(simd::V128_AND);
        self.f.lg(L_V0);
        self.f.lg(L_V0);
        self.f.simd(if double { simd::F64X2_ABS } else { simd::F32X4_ABS });
        self.fp_const(min_normal(double), double);
        self.f.simd(if double { simd::F64X2_SPLAT } else { simd::F32X4_SPLAT });
        self.f.simd(if double { simd::F64X2_LT } else { simd::F32X4_LT });
        self.f.simd(simd::V128_BITSELECT);
        self.f.op(ELSE);
        self.f.lg(L_V0);
        self.f.end();
    }

    /// The vector in `L_V0` with a NaN lane replaced by the default NaN, if DN asks.
    fn vec_default_nan(&mut self, double: bool) {
        self.fpcr_flag(FPCR_DN);
        self.f.op(IF);
        self.f.body.push(V128);
        self.fp_const(default_nan(double), double);
        self.f.simd(if double { simd::F64X2_SPLAT } else { simd::F32X4_SPLAT });
        self.f.lg(L_V0);
        self.f.lg(L_V0);
        self.f.lg(L_V0);
        self.f.simd(if double { simd::F64X2_NE } else { simd::F32X4_NE });
        self.f.simd(simd::V128_BITSELECT);
        self.f.op(ELSE);
        self.f.lg(L_V0);
        self.f.end();
    }

    /// One vector FP operation, with the flushing path emitted only where FPCR asks for it.
    fn vec3_fp(&mut self, rn: u32, rm: u32, rd: u32, double: bool, op: u32, post: &[u32]) {
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_arg(rn, double);
        self.vec_arg(rm, double);
        self.f.simd(op);
        for &p in post {
            self.f.simd(p);
        }
        self.vec_fixup(double);
        self.setv(rd);
        self.f.op(ELSE);
        self.getv(rn);
        self.getv(rm);
        self.f.simd(op);
        for &p in post {
            self.f.simd(p);
        }
        self.setv(rd);
        self.f.end();
    }

    /// `fmla` and `fmls`: the destination and the product, with FZ and DN when the guest asks.
    fn vec_mac_fp(&mut self, rn: u32, rm: u32, rd: u32, double: bool, op: u32) {
        let mul = if double { simd::F64X2_MUL } else { simd::F32X4_MUL };
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_mac(rn, rm, rd, double, mul, op, true);
        self.setv(rd);
        self.f.op(ELSE);
        self.vec_mac(rn, rm, rd, double, mul, op, false);
        self.setv(rd);
        self.f.end();
    }

    fn vec_mac(&mut self, rn: u32, rm: u32, rd: u32, double: bool, mul: u32, op: u32, flush: bool) {
        self.vec_arg(rd, double);
        self.vec_arg(rn, double);
        self.vec_arg(rm, double);
        self.f.simd(mul);
        self.f.simd(op);
        if flush {
            self.vec_fixup(double);
        }
    }

    /// One lane of `r`, broadcast to every lane: the operand a by-element form multiplies by.
    fn splat_lane(&mut self, r: u32, index: u32, size: u32) {
        const EXTRACT: [u32; 4] = [
            simd::I8X16_EXTRACT_LANE_S,
            simd::I16X8_EXTRACT_LANE_S,
            simd::I32X4_EXTRACT_LANE,
            simd::I64X2_EXTRACT_LANE,
        ];
        const SPLAT: [u32; 4] = [simd::I8X16_SPLAT, simd::I16X8_SPLAT, simd::I32X4_SPLAT, simd::I64X2_SPLAT];
        let k = size as usize;
        self.getv(r);
        self.f.simd_lane(EXTRACT[k], index as u8);
        self.f.simd(SPLAT[k]);
    }

    /// The by-element forms: one lane of `rm`, broadcast, is one operand of the elementwise
    /// operation and `rn` is the other. `size` is the lane width (8, 16, 32 or 64-bit) and `index`
    /// the lane, named by the instruction's H, L and M bits.
    fn vec_by_element(
        &mut self,
        addr: u64,
        q: bool,
        u: bool,
        size: u32,
        op: u32,
        index: u32,
        rn: u32,
        rm: u32,
        rd: u32,
    ) -> Result<(), String> {
        let lane = index & ((16 >> size) - 1);
        self.splat_lane(rm, lane, size);
        self.f.ls(L_V4);
        // The FP group takes 32-bit lanes when size is 2 and 64-bit ones when it is 3, and the U bit
        // is part of the opcode there: that is what tells fmulx from fmul.
        let double = size & 1 == 1;
        match (size, op, u) {
            (2 | 3, 0b0001, false) => {
                let add = if double { simd::F64X2_ADD } else { simd::F32X4_ADD };
                self.vec_mac_fp(rn, SCRATCH_V, rd, double, add);
            }
            (2 | 3, 0b0101, false) => {
                let sub = if double { simd::F64X2_SUB } else { simd::F32X4_SUB };
                self.vec_mac_fp(rn, SCRATCH_V, rd, double, sub);
            }
            // fmulx is fmul except for zero times infinity, as in the elementwise form.
            (2 | 3, 0b1001, false) | (2 | 3, 0b1001, true) => {
                let mul = if double { simd::F64X2_MUL } else { simd::F32X4_MUL };
                self.vec3_fp(rn, SCRATCH_V, rd, double, mul, &[]);
            }
            (1 | 2 | 3, 0b1000, false) => {
                let mul = self.lanes_op(size, [0, simd::I16X8_MUL, simd::I32X4_MUL, simd::I64X2_MUL]);
                let Some(mul) = mul.filter(|m| *m != 0) else {
                    return self.refuse(format!("8-bit by-element multiply at 0x{addr:x}"));
                };
                self.vec3(rn, SCRATCH_V, rd, mul);
            }
            (1 | 2, 0b0000, true) | (1 | 2, 0b0100, true) => {
                let mls = op == 0b0100;
                let mul = self.lanes_op(size, [0, simd::I16X8_MUL, simd::I32X4_MUL, 0]).unwrap_or(0);
                let (add, sub) = if size == 1 {
                    (simd::I16X8_ADD, simd::I16X8_SUB)
                } else {
                    (simd::I32X4_ADD, simd::I32X4_SUB)
                };
                if mul == 0 {
                    return self.refuse(format!("unsupported by-element {op:04b} at 0x{addr:x}"));
                }
                if mls {
                    // mls is rd - rn*rm: the destination is the minuend.
                    self.getv(rd);
                    self.getv(rn);
                    self.getv(SCRATCH_V);
                    self.f.simd(mul);
                    self.f.simd(sub);
                } else {
                    self.getv(rn);
                    self.getv(SCRATCH_V);
                    self.f.simd(mul);
                    self.getv(rd);
                    self.f.simd(add);
                }
                self.setv(rd);
            }
            // smull, umull and the accumulating pair: the lane is in every half of the broadcast, so
            // the widening multiply reads the one the q bit asks for.
            (1 | 2, 0b1010, _) | (1 | 2, 0b0010, _) => {
                let accumulate = op == 0b0010;
                let (mul, acc) = match (size, q, u) {
                    (1, false, false) => (simd::I32X4_EXTMUL_LOW_I16X8_S, simd::I32X4_ADD),
                    (1, true, false) => (simd::I32X4_EXTMUL_HIGH_I16X8_S, simd::I32X4_ADD),
                    (1, false, true) => (simd::I32X4_EXTMUL_LOW_I16X8_U, simd::I32X4_ADD),
                    (1, true, true) => (simd::I32X4_EXTMUL_HIGH_I16X8_U, simd::I32X4_ADD),
                    (2, false, false) => (simd::I64X2_EXTMUL_LOW_I32X4_S, simd::I64X2_ADD),
                    (2, true, false) => (simd::I64X2_EXTMUL_HIGH_I32X4_S, simd::I64X2_ADD),
                    (2, false, true) => (simd::I64X2_EXTMUL_LOW_I32X4_U, simd::I64X2_ADD),
                    (_, true, true) => (simd::I64X2_EXTMUL_HIGH_I32X4_U, simd::I64X2_ADD),
                    _ => return self.refuse(format!("by-element long multiply of size {size} at 0x{addr:x}")),
                };
                self.getv(rn);
                self.getv(SCRATCH_V);
                self.f.simd(mul);
                if accumulate {
                    self.f.ls(L_V0);
                    self.getv(rd);
                    self.f.lg(L_V0);
                    self.f.simd(acc);
                }
                self.setv(rd);
            }
            _ => {
                return self.refuse(format!(
                    "unsupported by-element form {op:04b} u={u} size={size} at 0x{addr:x}"
                ))
            }
        }
        Ok(())
    }

    /// One unary vector FP operation, on the same terms.
    fn vec2_fp(&mut self, rn: u32, rd: u32, double: bool, op: u32) {
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_arg(rn, double);
        self.f.simd(op);
        self.vec_fixup(double);
        self.setv(rd);
        self.f.op(ELSE);
        self.vec2(rn, rd, op);
        self.f.end();
    }

    /// One vector FP comparison. FZ flushes denormal operands, and the answer is a mask of lanes
    /// rather than a number: nothing flushes it, and DN has no NaN in it to replace.
    fn vec_cmp_fp(&mut self, rn: u32, rm: u32, rd: u32, double: bool, op: u32, absolute: bool) {
        let abs = if double { simd::F64X2_ABS } else { simd::F32X4_ABS };
        self.fpcr_flag(FPCR_FZ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_arg(rn, double);
        if absolute {
            self.f.simd(abs);
        }
        self.vec_arg(rm, double);
        if absolute {
            self.f.simd(abs);
        }
        self.f.simd(op);
        self.setv(rd);
        self.f.op(ELSE);
        self.getv(rn);
        if absolute {
            self.f.simd(abs);
        }
        self.getv(rm);
        if absolute {
            self.f.simd(abs);
        }
        self.f.simd(op);
        self.setv(rd);
        self.f.end();
    }

    /// The same against zero, which `fcmeq #0.0` and its siblings compare with: FZ is what makes a
    /// denormal operand equal to it, and both zeros are one value to a comparison.
    fn vec_cmp_fp_zero(&mut self, rn: u32, rd: u32, double: bool, op: u32) {
        self.fpcr_flag(FPCR_FZ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_arg(rn, double);
        self.f.v128c([0; 16]);
        self.f.simd(op);
        self.setv(rd);
        self.f.op(ELSE);
        self.getv(rn);
        self.f.v128c([0; 16]);
        self.f.simd(op);
        self.setv(rd);
        self.f.end();
    }

    /// Float to integer, lane by lane. `round` is the step the opcode names, and what follows it is
    /// the rule ARM gives the conversion: out of range saturates, a NaN becomes zero.
    fn vec_fp_to_int(
        &mut self,
        rn: u32,
        rd: u32,
        double: bool,
        round: Option<u32>,
        unsigned: bool,
    ) {
        self.fpcr_flag(FPCR_FZ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.vec_arg(rn, double);
        self.fp_to_int_into(rd, double, round, unsigned);
        self.f.op(ELSE);
        self.getv(rn);
        self.fp_to_int_into(rd, double, round, unsigned);
        self.f.end();
    }

    /// The conversion itself, from the vector on the stack.
    fn fp_to_int_into(&mut self, rd: u32, double: bool, round: Option<u32>, unsigned: bool) {
        if let Some(r) = round {
            self.f.simd(r);
        }
        if double {
            // The one wasm instruction that truncates two lanes from f64 makes 32-bit integers of
            // them, so a 64-bit lane goes through the scalar instruction, one at a time.
            self.f.ls(L_V1);
            self.f.v128c([0; 16]);
            for lane in 0..2 {
                self.f.lg(L_V1);
                self.f.simd_lane(simd::F64X2_EXTRACT_LANE, lane);
                self.f.sat(if unsigned {
                    sat::I64_TRUNC_SAT_F64_U
                } else {
                    sat::I64_TRUNC_SAT_F64_S
                });
                self.f.simd_lane(simd::I64X2_REPLACE_LANE, lane);
            }
        } else {
            self.f.simd(if unsigned {
                simd::I32X4_TRUNC_SAT_F32X4_U
            } else {
                simd::I32X4_TRUNC_SAT_F32X4_S
            });
        }
        self.setv(rd);
    }

    /// A vector operand of an FP operation, whose denormal lanes FZ flushes.
    fn vec_arg(&mut self, r: u32, double: bool) {
        self.getv(r);
        self.f.ls(L_V0);
        self.vec_denormal(double);
    }

    /// The vector result in `r`, having let FZ and DN at it.
    fn vec_fixup_reg(&mut self, r: u32, double: bool) {
        self.fpcr_flag(FPCR_FZ | FPCR_DN);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.getv(r);
        self.vec_fixup(double);
        self.setv(r);
        self.f.end();
    }

    /// The result of an FP operation into lane 0 of `r`, having let FZ and DN at it.
    fn fp_out(&mut self, r: u32, double: bool, flush: bool) {
        if flush {
            self.fp_fixup(double);
        }
        self.fp_put(r, double);
    }

    /// The f64 in `L_F0` as an f32, rounded in the mode FPCR names. `F32_DEMOTE_F64` is nearest,
    /// so the other three modes start there and move one ulp: comparing the demoted value with the
    /// source says which way the answer lies, and a step is one off the f32 pattern.
    fn fp_narrow(&mut self) {
        self.fpcr_rmode();
        self.f.op(I32_EQZ);
        self.f.op(IF);
        self.f.body.push(F32);
        self.f.lg(L_F0);
        self.f.op(F32_DEMOTE_F64);
        self.f.op(ELSE);
        self.f.lg(L_F0);
        self.f.op(F32_DEMOTE_F64);
        self.f.ls(L_S0);
        // Which way the answer lies from the nearest f32, as a step of -1, 0 or 1 on the pattern.
        // A step there moves the magnitude either way depending on the sign, so towards +inf is
        // one up above zero and one down below it, and towards zero is always one down.
        self.f.i32c(0);
        self.f.ls(L_TI);
        self.fpcr_rmode();
        self.f.i32c(1);
        self.f.op(I32_EQ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.narrow_beyond(true);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.narrow_step(1, -1);
        self.f.end();
        self.f.end();
        self.fpcr_rmode();
        self.f.i32c(2);
        self.f.op(I32_EQ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.narrow_beyond(false);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.narrow_step(-1, 1);
        self.f.end();
        self.f.end();
        self.fpcr_rmode();
        self.f.i32c(3);
        self.f.op(I32_EQ);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.lg(L_S0);
        self.f.op(F64_PROMOTE_F32);
        self.f.op(F64_ABS);
        self.f.lg(L_F0);
        self.f.op(F64_ABS);
        self.f.op(F64_GT);
        self.f.op(IF);
        self.f.body.push(0x40);
        self.f.i32c(-1);
        self.f.ls(L_TI);
        self.f.end();
        self.f.end();
        // A step off zero lands on the smallest denormal, whose pattern is not zero minus one.
        self.f.lg(L_F0);
        self.fp_const(0, true);
        self.f.op(F64_LT);
        self.f.op(IF);
        self.f.body.push(I32);
        self.f.i32c(0x8000_0001u32 as i32);
        self.f.op(ELSE);
        self.f.i32c(1);
        self.f.end();
        self.f.lg(L_S0);
        self.f.op(I32_REINTERPRET_F32);
        self.f.lg(L_TI);
        self.f.op(I32_ADD);
        self.f.lg(L_S0);
        self.f.op(I32_REINTERPRET_F32);
        self.f.i32c(0x7fff_ffff);
        self.f.op(I32_AND);
        self.f.op(I32_EQZ);
        self.f.lg(L_TI);
        self.f.i32c(0);
        self.f.op(I32_NE);
        self.f.op(I32_AND);
        self.f.op(SELECT);
        self.f.op(F32_REINTERPRET_I32);
        self.f.end();
    }

    /// The pattern step for a source of this sign: `positive` above zero, `negative` below it.
    fn narrow_step(&mut self, positive: i32, negative: i32) {
        self.f.lg(L_F0);
        self.fp_const(0, true);
        self.f.op(F64_LT);
        self.f.op(IF);
        self.f.body.push(I32);
        self.f.i32c(negative);
        self.f.op(ELSE);
        self.f.i32c(positive);
        self.f.end();
        self.f.ls(L_TI);
    }

    /// Whether the nearest f32 in `L_S0` is above the source in `L_F0` (`up`) or below it.
    fn narrow_beyond(&mut self, up: bool) {
        self.f.lg(L_S0);
        self.f.op(F64_PROMOTE_F32);
        self.f.lg(L_F0);
        self.f.op(if up { F64_LT } else { F64_GT });
    }

    /// The integer on the stack as a float, rounded in the mode FPCR names. `sf` and `signed` are
    /// the guest's register, `double` the width written, and `fbits` the fixed-point form's count,
    /// which scales by an exact power of two after the one rounding the instruction asks for.
    fn fp_from_int(&mut self, sf: bool, signed: bool, double: bool, fbits: u32) {
        let ty = if double { F64 } else { F32 };
        let tmp = if double { L_F0 } else { L_S0 };
        let to_float = match (sf, double, signed) {
            (true, true, false) => F64_CONVERT_I64_U,
            (true, true, true) => F64_CONVERT_I64_S,
            (true, false, false) => F32_CONVERT_I64_U,
            (true, false, true) => F32_CONVERT_I64_S,
            (false, true, false) => F64_CONVERT_I32_U,
            (false, true, true) => F64_CONVERT_I32_S,
            (false, false, false) => F32_CONVERT_I32_U,
            (false, false, true) => F32_CONVERT_I32_S,
        };
        if sf {
            self.f.ls(L_T0);
        } else {
            self.f.ls(L_TI);
        }
        self.fpcr_rmode();
        self.f.op(I32_EQZ);
        self.f.op(IF);
        self.f.body.push(ty);
        self.f.lg(if sf { L_T0 } else { L_TI });
        self.f.op(to_float);
        self.fp_scale(fbits, double);
        self.f.op(ELSE);
        if !sf {
            self.f.lg(L_TI);
            self.f.op(if signed { I64_EXTEND_I32_S } else { I64_EXTEND_I32_U });
            self.f.ls(L_T0);
        }
        // The exact value is the integer itself, so the rounding happens on the integer: drop the
        // low bits the significand cannot hold, and add the step those bits are worth when the mode
        // wants the value that dropping them cannot reach. The magnitude is rounded, and the sign
        // carried separately, because a two's complement integer has no symmetric range.
        if signed {
            self.f.lg(L_T0);
            self.f.i64c(0);
            self.f.op(I64_LT_S);
            self.f.ls(L_TI);
            self.f.lg(L_TI);
            self.f.op(IF);
            self.f.body.push(I64);
            self.f.i64c(0);
            self.f.lg(L_T0);
            self.f.op(I64_SUB);
            self.f.op(ELSE);
            self.f.lg(L_T0);
            self.f.end();
        } else {
            self.f.i32c(0);
            self.f.ls(L_TI);
            self.f.lg(L_T0);
        }
        self.f.ls(L_T1);
        // The shift is how far the significand falls short of the magnitude's own length, and zero
        // when the whole number fits.
        self.f.i64c(64);
        self.f.lg(L_T1);
        self.f.op(I64_CLZ);
        self.f.op(I64_SUB);
        self.f.i64c(if double { 53 } else { 24 });
        self.f.op(I64_SUB);
        self.f.ls(L_T2);
        self.f.lg(L_T2);
        self.f.lg(L_T2);
        self.f.i64c(63);
        self.f.op(I64_SHR_S);
        self.f.i64c(-1);
        self.f.op(I64_XOR);
        self.f.op(I64_AND);
        self.f.ls(L_T2);
        self.f.i64c(1);
        self.f.lg(L_T2);
        self.f.op(I64_SHL);
        self.f.ls(L_T3);
        self.f.lg(L_T1);
        self.f.lg(L_T3);
        self.f.i64c(1);
        self.f.op(I64_SUB);
        self.f.op(I64_AND);
        self.f.ls(L_T4);
        self.f.lg(L_T1);
        self.f.lg(L_T4);
        self.f.op(I64_SUB);
        self.f.ls(L_T1);
        // The magnitude steps up when the mode rounds away from zero on that side of it, which is
        // towards +inf above zero and towards -inf below.
        self.f.lg(L_T4);
        self.f.op(I64_EQZ);
        self.f.op(I32_EQZ);
        self.fpcr_rmode();
        self.f.i32c(1);
        self.f.op(I32_EQ);
        self.f.lg(L_TI);
        self.f.op(I32_EQZ);
        self.f.op(I32_AND);
        self.fpcr_rmode();
        self.f.i32c(2);
        self.f.op(I32_EQ);
        self.f.lg(L_TI);
        self.f.op(I32_AND);
        self.f.op(I32_OR);
        self.f.op(I32_AND);
        self.f.op(IF);
        self.f.body.push(ty);
        self.f.lg(L_T1);
        self.f.op(if double { F64_CONVERT_I64_U } else { F32_CONVERT_I64_U });
        self.f.lg(L_T3);
        self.f.op(if double { F64_CONVERT_I64_U } else { F32_CONVERT_I64_U });
        self.f.op(if double { F64_ADD } else { F32_ADD });
        self.f.op(ELSE);
        self.f.lg(L_T1);
        self.f.op(if double { F64_CONVERT_I64_U } else { F32_CONVERT_I64_U });
        self.f.end();
        self.f.ls(tmp);
        self.f.lg(L_TI);
        self.f.op(IF);
        self.f.body.push(ty);
        self.f.lg(tmp);
        self.f.op(if double { F64_NEG } else { F32_NEG });
        self.f.op(ELSE);
        self.f.lg(tmp);
        self.f.end();
        self.fp_scale(fbits, double);
        self.f.end();
    }

    /// The fixed-point form's exact scaling, which only moves the significand unless the result
    /// lands in the denormal range.
    fn fp_scale(&mut self, fbits: u32, double: bool) {
        if fbits > 0 {
            if double {
                self.f.f64c(2f64.powi(-(fbits as i32)).to_bits());
                self.f.op(F64_MUL);
            } else {
                self.f.f32c(2f32.powi(-(fbits as i32)).to_bits());
                self.f.op(F32_MUL);
            }
        }
    }

    fn fp_get(&mut self, r: u32, double: bool) {
        self.getv(r);
        self.f.simd_lane(if double { simd::F64X2_EXTRACT_LANE } else { simd::F32X4_EXTRACT_LANE }, 0);
    }

    /// A cleared register for a scalar result to land in lane 0 of: a scalar write zeroes the rest
    /// of the register, so the whole 128 bits are built rather than patched into what was there.
    fn fp_base(&mut self) {
        self.f.v128c([0; 16]);
    }

    /// Store the scalar on the stack into lane 0 of `r`, leaving the rest zero.
    fn fp_put(&mut self, r: u32, double: bool) {
        self.f.simd_lane(if double { simd::F64X2_REPLACE_LANE } else { simd::F32X4_REPLACE_LANE }, 0);
        self.setv(r);
    }

    fn fp_const(&mut self, bits: u64, double: bool) {
        if double {
            self.f.f64c(bits);
        } else {
            self.f.f32c(bits as u32);
        }
    }

    /// The second operand of a comparison, which is `+0.0` in the form that names no register.
    fn fp_other(&mut self, r: u32, zero: bool, double: bool) {
        if zero {
            self.fp_const(0, double);
        } else {
            self.fp_get(r, double);
        }
    }

    /// Push whether the scalar in `r` is a NaN, which is the only thing that tells wasm's min and
    /// max apart from AArch64's.
    fn fp_is_nan(&mut self, r: u32, double: bool) {
        self.fp_get(r, double);
        self.fp_get(r, double);
        self.f.op(if double { F64_NE } else { F32_NE });
    }

    /// The bit pattern of a scalar, for the NaN questions that only bits can answer.
    fn fp_bits(&mut self, r: u32, double: bool) {
        self.fp_get(r, double);
        self.f.op(if double { I64_REINTERPRET_F64 } else { I32_REINTERPRET_F32 });
    }

    /// The quiet form of a NaN: the bit that says it will not signal again.
    fn fp_quiet(&mut self, r: u32, double: bool) {
        let quiet = if double { 0x0008_0000_0000_0000u64 } else { 0x0040_0000 };
        self.fp_bits(r, double);
        if double {
            self.f.i64c(quiet as i64);
            self.f.op(I64_OR);
            self.f.op(F64_REINTERPRET_I64);
        } else {
            self.f.i32c(quiet as i32);
            self.f.op(I32_OR);
            self.f.op(F32_REINTERPRET_I32);
        }
    }

    /// Whether the scalar in `r` is a NaN that would signal.
    fn fp_is_snan(&mut self, r: u32, double: bool) {
        let quiet = if double { 0x0008_0000_0000_0000u64 } else { 0x0040_0000 };
        self.fp_is_nan(r, double);
        self.fp_bits(r, double);
        if double {
            self.f.i64c(quiet as i64);
            self.f.op(I64_AND);
            self.f.op(I64_EQZ);
        } else {
            self.f.i32c(quiet as i32);
            self.f.op(I32_AND);
            self.f.op(I32_EQZ);
        }
        self.f.op(I32_AND);
    }

    /// `fmax`/`fmin` and their number forms. A signalling NaN wins over everything, quieted; a
    /// quiet one wins over the number in the ordinary form and loses to it in the number form.
    /// wasm's min and max do neither, and their NaN is whatever the engine picks.
    fn fp_minmax(&mut self, rn: u32, rm: u32, double: bool, max: bool, number: bool) {
        let scalar = if double { F64 } else { F32 };
        let op = match (max, double) {
            (true, true) => F64_MAX,
            (true, false) => F32_MAX,
            (false, true) => F64_MIN,
            (false, false) => F32_MIN,
        };
        self.fp_is_nan(rn, double);
        self.fp_is_nan(rm, double);
        self.f.op(I32_OR);
        self.f.op(I32_EQZ);
        self.f.op(IF);
        self.f.body.push(scalar);
        self.fp_arg(rn, double, true);
        self.fp_arg(rm, double, true);
        self.f.op(op);
        self.f.op(ELSE);
        self.fp_is_snan(rn, double);
        self.f.op(IF);
        self.f.body.push(scalar);
        self.fp_quiet(rn, double);
        self.f.op(ELSE);
        self.fp_is_snan(rm, double);
        self.f.op(IF);
        self.f.body.push(scalar);
        self.fp_quiet(rm, double);
        self.f.op(ELSE);
        self.fp_is_nan(rn, double);
        self.f.op(IF);
        self.f.body.push(scalar);
        self.fp_get(if number { rm } else { rn }, double);
        self.f.op(ELSE);
        self.fp_get(if number { rn } else { rm }, double);
        self.f.end();
        self.f.end();
        self.f.end();
        self.f.end();
    }

    /// `frinta`: round to nearest with ties away from zero, which wasm does not have. Rounding
    /// through a double is exact for a single, and the result of rounding is always representable.
    fn fp_round_away(&mut self, r: u32, double: bool) {
        self.fp_get(r, double);
        if !double {
            self.f.op(F64_PROMOTE_F32);
        }
        self.f.ls(L_F0);
        self.f.lg(L_F0);
        self.f.op(F64_TRUNC);
        self.f.ls(L_F1);
        self.f.lg(L_F0);
        self.f.lg(L_F1);
        self.f.op(F64_SUB);
        self.f.op(F64_ABS);
        self.f.f64c(0.5f64.to_bits());
        self.f.op(F64_GE);
        self.f.op(IF);
        self.f.body.push(F64);
        self.f.lg(L_F1);
        // copysign takes its magnitude first and its sign second, so the one goes on first.
        self.f.f64c(1.0f64.to_bits());
        self.f.lg(L_F0);
        self.f.op(F64_COPYSIGN);
        self.f.op(F64_ADD);
        self.f.op(ELSE);
        self.f.lg(L_F1);
        self.f.end();
        if !double {
            self.f.op(F32_DEMOTE_F64);
        }
    }

    /// A vector register read into a scratch local, so a second read can follow.
    fn savev(&mut self, r: u32, tmp: u32) {
        self.getv(r);
        self.f.ls(tmp);
    }

    fn vload(&mut self, width: u32, addr: u32, rt: u32) {
        self.vload_local(width, addr, NVEC0 + rt);
    }

    /// The same load into a scratch local, for a form whose destination registers are still the
    /// source of the next step.
    fn vload_local(&mut self, width: u32, addr: u32, local: u32) {
        match width {
            16 | 8 | 4 => {
                let acc = match width {
                    16 => Access::VLoad128,
                    8 => Access::VLoad64,
                    _ => Access::VLoad32,
                };
                self.load_access(addr, acc);
            }
            _ => {
                // The two- and one-byte forms are a scalar load into lane 0, which is the width the
                // access is even when the register is 128 bits.
                self.f.v128c([0; 16]);
                self.load_access(addr, if width == 2 { Access::Load16U } else { Access::Load8U });
                self.f.simd_lane(simd::I32X4_REPLACE_LANE, 0);
            }
        }
        self.f.ls(local);
    }

    fn vstore(&mut self, width: u32, addr: u32, rt: u32) {
        self.vstore_local(width, addr, NVEC0 + rt);
    }

    fn vstore_local(&mut self, width: u32, addr: u32, local: u32) {
        match width {
            16 => self.store_access(addr, Access::VStore128, StoreValue::Vec(local)),
            8 => self.store_access(addr, Access::VStore64, StoreValue::Vec(local)),
            4 => self.store_access(addr, Access::VStore32, StoreValue::Vec(local)),
            2 => self.store_access(
                addr,
                Access::Store16,
                StoreValue::Lane(local, simd::I16X8_EXTRACT_LANE_U, 0),
            ),
            _ => self.store_access(
                addr,
                Access::Store8,
                StoreValue::Lane(local, simd::I8X16_EXTRACT_LANE_U, 0),
            ),
        }
    }

    /// Writeback of the addressing-mode increment for the paired and multi-register forms.
    fn writeback(&mut self, rn: u32, base: u32, add: i64) {
        self.f.lg(base);
        if add != 0 {
            self.f.i64c(add);
            self.f.op(I64_ADD);
        }
        self.f.ls(rn);
    }

    /// Store a value already in a scratch local into a guest register, honouring the zero register.
    fn set_loaded(&mut self, r: u32, tmp: u32) {
        if r == 31 {
            return;
        }
        self.f.lg(tmp);
        self.f.ls(r);
    }

    /// A single `v128` op with two vector sources and a vector destination.
    fn vec3(&mut self, rn: u32, rm: u32, rd: u32, op: u32) {
        self.getv(rn);
        self.getv(rm);
        self.f.simd(op);
        self.setv(rd);
    }

    fn vec2(&mut self, rn: u32, rd: u32, op: u32) {
        self.getv(rn);
        self.f.simd(op);
        self.setv(rd);
    }

    /// Rotate each 64-bit lane of the vector on the stack right by `right`: the two shifts of the
    /// count and its complement, or nothing at all for a count of none.
    fn rotate_right(&mut self, right: u32) {
        if right == 0 {
            return;
        }
        self.f.ls(L_V0);
        self.f.lg(L_V0);
        self.f.i32c(right as i32);
        self.f.simd(simd::I64X2_SHR_U);
        self.f.lg(L_V0);
        self.f.i32c((64 - right) as i32);
        self.f.simd(simd::I64X2_SHL);
        self.f.simd(simd::V128_OR);
    }

    /// `fmax`/`fmin` and their `nm` pair, lane by lane. A lane with a NaN on both sides keeps the
    /// first of them in the order the architecture passes NaN operands on, quieted - a signalling
    /// one before a quiet one, and the first operand before the second - and the two forms part
    /// only where one side is a number: the plain form passes the NaN on, `nm` answers the number.
    /// wasm's own max decides a NaN lane for itself, so every such lane is put right afterwards.
    fn vec_minmax(&mut self, rn: u32, rm: u32, rd: u32, double: bool, max: bool, number: bool) {
        self.getv(rn);
        self.f.ls(L_V0);
        self.getv(rm);
        self.f.ls(L_V1);
        self.minmax_into(double, max, number);
        self.f.lg(L_V2);
        self.setv(rd);
    }

    /// The same, on the two operands the caller left in the first two scratch values, with the
    /// answer in the third: a reduction has to fold a vector against a copy of itself.
    fn minmax_into(&mut self, double: bool, max: bool, number: bool) {
        let (op, ne, eq) = if double {
            (
                if max { simd::F64X2_MAX } else { simd::F64X2_MIN },
                simd::F64X2_NE,
                simd::I64X2_EQ,
            )
        } else {
            (
                if max { simd::F32X4_MAX } else { simd::F32X4_MIN },
                simd::F32X4_NE,
                simd::I32X4_EQ,
            )
        };
        let quiet = lane_repeat(double, 0x0008_0000_0000_0000, 0x0040_0000);
        self.f.lg(L_V0);
        self.f.lg(L_V1);
        self.f.simd(op);
        self.f.ls(L_V2);
        // `bitselect` takes its first operand where the mask is set, so each step names what the
        // lanes it covers should hold, and the one that is not a NaN comes next.
        self.nan_lanes_quiet(L_V1, L_V2, ne, quiet);
        self.nan_lanes_quiet(L_V0, L_V2, ne, quiet);
        // The second operand signalling where the first is only quiet is the one passed on.
        self.f.lg(L_V1);
        self.f.v128c(quiet);
        self.f.simd(simd::V128_OR);
        self.f.lg(L_V2);
        self.f.lg(L_V1);
        self.f.lg(L_V1);
        self.f.simd(ne);
        self.f.lg(L_V1);
        self.f.v128c(quiet);
        self.f.simd(simd::V128_AND);
        self.f.v128c([0; 16]);
        self.f.simd(eq);
        self.f.simd(simd::V128_AND);
        self.f.lg(L_V0);
        self.f.v128c(quiet);
        self.f.simd(simd::V128_AND);
        self.f.v128c([0; 16]);
        self.f.simd(eq);
        self.f.simd(simd::V128_ANDNOT);
        self.f.simd(simd::V128_BITSELECT);
        self.f.ls(L_V2);
        if number {
            // One NaN and one number: the number is the answer.
            self.nan_lanes_take_number(L_V1, L_V0, L_V2, ne, eq, quiet);
            self.nan_lanes_take_number(L_V0, L_V1, L_V2, ne, eq, quiet);
        }
    }

    /// The lanes of `scratch` where `other` is a NaN, taken as its quiet form.
    fn nan_lanes_quiet(&mut self, other: u32, scratch: u32, ne: u32, quiet: [u8; 16]) {
        self.f.lg(other);
        self.f.v128c(quiet);
        self.f.simd(simd::V128_OR);
        self.f.lg(scratch);
        self.f.lg(other);
        self.f.lg(other);
        self.f.simd(ne);
        self.f.simd(simd::V128_BITSELECT);
        self.f.ls(scratch);
    }

    /// The lanes of `scratch` where `nan` is a quiet NaN and `number` is not a NaN: those take the
    /// number, which is the whole difference `nm` has from the plain max and min. A signalling NaN
    /// is not one of them: it is passed on, quieted, by both forms.
    fn nan_lanes_take_number(
        &mut self,
        nan: u32,
        number: u32,
        scratch: u32,
        ne: u32,
        eq: u32,
        quiet: [u8; 16],
    ) {
        self.f.lg(number);
        self.f.lg(scratch);
        self.f.lg(nan);
        self.f.lg(nan);
        self.f.simd(ne);
        self.f.lg(number);
        self.f.lg(number);
        self.f.simd(ne);
        self.f.simd(simd::V128_NOT);
        self.f.simd(simd::V128_AND);
        self.f.lg(nan);
        self.f.v128c(quiet);
        self.f.simd(simd::V128_AND);
        self.f.v128c([0; 16]);
        self.f.simd(eq);
        self.f.simd(simd::V128_ANDNOT);
        self.f.simd(simd::V128_BITSELECT);
        self.f.ls(scratch);
    }

    /// Round to integral with ties away from zero, lane by lane: the truncation plus one in the
    /// direction of the sign where half a lane or more was left over. A value that is already an
    /// integer, and an infinity or a NaN, come back as they are, because their leftover is either
    /// zero or not a number.
    fn vec_round_away(&mut self, rn: u32, rd: u32, double: bool) {
        let (trunc, sub, abs, ge, add) = if double {
            (
                simd::F64X2_TRUNC,
                simd::F64X2_SUB,
                simd::F64X2_ABS,
                simd::F64X2_GE,
                simd::F64X2_ADD,
            )
        } else {
            (
                simd::F32X4_TRUNC,
                simd::F32X4_SUB,
                simd::F32X4_ABS,
                simd::F32X4_GE,
                simd::F32X4_ADD,
            )
        };
        self.getv(rn);
        self.f.simd(trunc);
        self.f.ls(L_V0);
        self.getv(rn);
        self.f.ls(L_V1);
        // The leftover, as a magnitude: what is left after the truncation, one way or the other.
        self.f.lg(L_V1);
        self.f.lg(L_V0);
        self.f.simd(sub);
        self.f.simd(abs);
        self.f.v128c(lane_repeat(double, 0x3fe0_0000_0000_0000, 0x3f00_0000));
        self.f.simd(ge);
        self.f.ls(L_V2);
        // One with the sign of the value, masked out where the leftover was less than a half.
        self.f.lg(L_V1);
        self.f.v128c(sign_mask(double));
        self.f.simd(simd::V128_AND);
        self.f.v128c(lane_repeat(double, 0x3ff0_0000_0000_0000, 0x3f80_0000));
        self.f.simd(simd::V128_OR);
        self.f.lg(L_V2);
        self.f.simd(simd::V128_AND);
        self.f.lg(L_V0);
        self.f.simd(add);
        self.setv(rd);
    }

    /// Element width code (0..3) to the matching wasm lane opcode, so one table can serve all sizes.
    fn lanes_op(&self, size: u32, ops: [u32; 4]) -> Option<u32> {
        if size > 3 {
            None
        } else {
            Some(ops[size as usize])
        }
    }

    /// Byte shuffle of two operands: `mask` holds 16 lane indices, 0..15 from `a`, 16..31 from `b`.
    fn shuffle(&mut self, a: u32, b: u32, mask: [u8; 16]) {
        self.f.lg(a);
        self.f.lg(b);
        self.f.simd(simd::I8X16_SHUFFLE);
        self.f.body.extend_from_slice(&mask);
    }


    /// A pairwise operation across adjacent lanes: `pairs(a)` in the low half, `pairs(b)` in the high.
    fn vec_pairwise(&mut self, size: u32, op: u32, rn: u32, rm: u32, rd: u32) {
        let (even, odd) = pair_masks(size);
        self.shuffle(NVEC0 + rn, NVEC0 + rm, even);
        self.f.ls(L_V0);
        self.shuffle(NVEC0 + rn, NVEC0 + rm, odd);
        self.f.ls(L_V1);
        self.f.lg(L_V0);
        self.f.lg(L_V1);
        self.f.simd(op);
        self.setv(rd);
    }

    /// The byte product of two vectors, which wasm has no lane opcode for: widen each half to 16
    /// bits, multiply, then take the low byte of every product.
    fn byte_mul(&mut self, rn: u32, rm: u32, out: u32) {
        self.getv(rn);
        self.f.simd(simd::I16X8_EXTEND_LOW_I8X16_U);
        self.f.ls(L_V2);
        self.getv(rm);
        self.f.simd(simd::I16X8_EXTEND_LOW_I8X16_U);
        self.f.lg(L_V2);
        self.f.simd(simd::I16X8_MUL);
        self.f.ls(L_V2);
        self.getv(rn);
        self.f.simd(simd::I16X8_EXTEND_HIGH_I8X16_U);
        self.f.ls(L_V3);
        self.getv(rm);
        self.f.simd(simd::I16X8_EXTEND_HIGH_I8X16_U);
        self.f.lg(L_V3);
        self.f.simd(simd::I16X8_MUL);
        self.f.ls(L_V3);
        self.shuffle(L_V2, L_V3, [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30]);
        self.f.ls(out);
    }

    /// `cmhi`/`cmhs` on 64-bit lanes: wasm has only the signed comparison, so flipping the sign bit
    /// of both operands turns it into the unsigned one.
    fn vec_cmp_64_unsigned(&mut self, rn: u32, rm: u32, rd: u32, strict: bool) {
        let mut sign = [0u8; 16];
        sign[7] = 0x80;
        sign[15] = 0x80;
        self.getv(rn);
        self.f.v128c(sign);
        self.f.simd(simd::V128_XOR);
        self.f.ls(L_V0);
        self.getv(rm);
        self.f.v128c(sign);
        self.f.simd(simd::V128_XOR);
        self.f.ls(L_V1);
        if strict {
            self.f.lg(L_V1);
            self.f.lg(L_V0);
            self.f.simd(simd::I64X2_LT_S);
        } else {
            self.f.lg(L_V0);
            self.f.lg(L_V1);
            self.f.simd(simd::I64X2_LT_S);
            self.f.simd(simd::V128_NOT);
        }
        self.setv(rd);
    }

    /// A vector with the same constant in every lane.
    fn splat_const(&mut self, size: u32, value: i64) {
        if size == 3 {
            self.f.i64c(value);
            self.f.simd(simd::I64X2_SPLAT);
        } else {
            self.f.i32c(value as i32);
            self.f.simd([simd::I8X16_SPLAT, simd::I16X8_SPLAT, simd::I32X4_SPLAT][size as usize]);
        }
    }

    /// `acc op= 2^k` for the lanes whose `count` has bit `k` set, for every bit of a lane's count.
    fn doubling_shift(&mut self, acc: u32, count: u32, op: u32, ne: u32, size: u32, steps: u32) {
        for k in 0..steps {
            self.f.lg(acc);
            self.f.i32c(1 << k);
            self.f.simd(op);
            self.f.lg(acc);
            self.f.lg(count);
            self.splat_const(size, 1 << k);
            self.f.simd(simd::V128_AND);
            self.f.v128c([0; 16]);
            self.f.simd(ne);
            self.f.simd(simd::V128_BITSELECT);
            self.f.ls(acc);
        }
    }

    /// `sshl`/`ushl`: a positive count in the second operand shifts left, a negative one shifts
    /// right, and a count that reaches the lane width leaves zero or, for the arithmetic form, the
    /// sign. Wasm shifts take one count for the whole vector and mask it, so each lane's count is
    /// applied as `log2(esize)` conditional doublings of the shift amount.
    fn vec_shift_by_lane(&mut self, addr: u64, size: u32, u: bool, rn: u32, rm: u32, rd: u32) -> Result<(), String> {
        let esize = 8i64 << size;
        let shl = self.lanes_op(size, [simd::I8X16_SHL, simd::I16X8_SHL, simd::I32X4_SHL, simd::I64X2_SHL]);
        let shr_s = self.lanes_op(size, [simd::I8X16_SHR_S, simd::I16X8_SHR_S, simd::I32X4_SHR_S, simd::I64X2_SHR_S]);
        let shr_u = self.lanes_op(size, [simd::I8X16_SHR_U, simd::I16X8_SHR_U, simd::I32X4_SHR_U, simd::I64X2_SHR_U]);
        let ge = self.lanes_op(size, [simd::I8X16_GE_S, simd::I16X8_GE_S, simd::I32X4_GE_S, simd::I64X2_GE_S]);
        let lt = self.lanes_op(size, [simd::I8X16_LT_S, simd::I16X8_LT_S, simd::I32X4_LT_S, simd::I64X2_LT_S]);
        let le = self.lanes_op(size, [simd::I8X16_LE_S, simd::I16X8_LE_S, simd::I32X4_LE_S, simd::I64X2_LE_S]);
        let ne = self.lanes_op(size, [simd::I8X16_NE, simd::I16X8_NE, simd::I32X4_NE, simd::I64X2_NE]);
        let sub = self.lanes_op(size, [simd::I8X16_SUB, simd::I16X8_SUB, simd::I32X4_SUB, simd::I64X2_SUB]);
        let (Some(shl), Some(shr_s), Some(shr_u), Some(ge), Some(lt), Some(le), Some(ne), Some(sub)) =
            (shl, shr_s, shr_u, ge, lt, le, ne, sub)
        else {
            return self.refuse(format!("unsupported lane shift at 0x{addr:x}"));
        };
        let steps = (esize as u32).trailing_zeros();

        // The shift amount of a lane is the low byte of that lane, as a signed 8-bit value.
        if size == 0 {
            self.getv(rm);
            self.f.ls(L_V1);
        } else {
            self.getv(rm);
            self.splat_const(size, 0xff);
            self.f.simd(simd::V128_AND);
            self.f.ls(L_V2);
            self.f.lg(L_V2);
            self.splat_const(size, 0x80);
            self.f.simd(ge);
            self.splat_const(size, 0x100);
            self.f.simd(simd::V128_AND);
            self.f.ls(L_V3);
            self.f.lg(L_V2);
            self.f.lg(L_V3);
            self.f.simd(sub);
            self.f.ls(L_V1);
        }
        self.f.v128c([0; 16]);
        self.f.lg(L_V1);
        self.f.simd(sub);
        self.f.ls(L_V2); // its negation, the right-shift amount

        self.getv(rn);
        self.f.ls(L_V0);
        self.doubling_shift(L_V0, L_V1, shl, ne, size, steps);
        self.f.lg(L_V0);
        self.f.lg(L_V1);
        self.f.v128c([0; 16]);
        self.f.simd(ge);
        self.f.lg(L_V1);
        self.splat_const(size, esize);
        self.f.simd(lt);
        self.f.simd(simd::V128_AND);
        self.f.simd(simd::V128_AND);
        self.f.ls(L_V3);

        self.getv(rn);
        self.f.ls(L_V0);
        self.doubling_shift(L_V0, L_V2, if u { shr_u } else { shr_s }, ne, size, steps);
        // The saturation term comes first: bitselect keeps its first operand where the mask is set.
        if u {
            self.f.v128c([0; 16]);
        } else {
            self.getv(rn);
            self.f.i32c((esize - 1) as i32);
            self.f.simd(shr_s);
            self.f.i32c((esize - 1) as i32);
            self.f.simd(shr_s);
        }
        self.f.lg(L_V0);
        self.f.lg(L_V1);
        self.splat_const(size, -esize);
        self.f.simd(le);
        self.f.simd(simd::V128_BITSELECT);
        self.f.lg(L_V1);
        self.f.v128c([0; 16]);
        self.f.simd(lt);
        self.f.simd(simd::V128_AND);
        self.f.lg(L_V3);
        self.f.simd(simd::V128_OR);
        self.setv(rd);
        Ok(())
    }

    /// A reduction across all lanes, confined to the element width and left in lane 0.
    fn vec_across(&mut self, size: u32, op: u32, rn: u32, rd: u32) {
        self.getv(rn);
        self.f.ls(L_V0);
        let lanes = 16u32 >> size;
        let mut width = lanes;
        while width > 1 {
            width /= 2;
            let mask = halve_mask(size, width);
            self.f.lg(L_V0);
            self.f.lg(L_V0);
            self.f.simd(simd::I8X16_SHUFFLE);
            self.f.body.extend_from_slice(&mask);
            self.f.ls(L_V1);
            self.f.lg(L_V0);
            self.f.lg(L_V1);
            self.f.simd(op);
            self.f.ls(L_V0);
        }
        // The partial sums past the first lane are dead: the reduction is a scalar result.
        self.f.lg(L_V0);
        self.f.v128c(lane_zero_mask(size));
        self.f.simd(simd::V128_AND);
        self.setv(rd);
    }

    /// The FP forms of the across group: a scalar out of the two lanes of a `d` register or the four
    /// of a `q` one, by folding the halves of the register together.
    fn vec_across_fp(&mut self, rn: u32, rd: u32, double: bool, max: bool) {
        self.getv(rn);
        self.f.ls(L_V0);
        self.f.lg(L_V0);
        self.f.lg(L_V0);
        self.f.simd(simd::I8X16_SHUFFLE);
        self.f.body.extend_from_slice(&swap_halves_mask());
        self.f.ls(L_V1);
        self.minmax_into(double, max, false);
        if !double {
            self.f.lg(L_V2);
            self.f.ls(L_V0);
            self.f.lg(L_V0);
            self.f.lg(L_V0);
            self.f.simd(simd::I8X16_SHUFFLE);
            self.f.body.extend_from_slice(&swap_words_mask());
            self.f.ls(L_V1);
            self.minmax_into(double, max, false);
        }
        // The lanes past the first are dead: a scalar result, with the rest of the register clear.
        self.f.lg(L_V2);
        self.f.v128c(lane_zero_mask(if double { 3 } else { 2 }));
        self.f.simd(simd::V128_AND);
        self.setv(rd);
    }

    /// `faddp` in its scalar form: the two lanes of a `d` register added.
    fn vec_across_fp_add(&mut self, rn: u32, rd: u32, double: bool) {
        let add = if double { simd::F64X2_ADD } else { simd::F32X4_ADD };
        self.getv(rn);
        self.f.ls(L_V0);
        self.f.lg(L_V0);
        self.f.lg(L_V0);
        self.f.simd(simd::I8X16_SHUFFLE);
        self.f.body.extend_from_slice(&swap_halves_mask());
        self.f.ls(L_V1);
        self.f.lg(L_V0);
        self.f.lg(L_V1);
        self.f.simd(add);
        self.f.v128c(lane_zero_mask(if double { 3 } else { 2 }));
        self.f.simd(simd::V128_AND);
        self.setv(rd);
    }

    /// Narrow a vector to half-width lanes, packed into the low 8 bytes and zeroing (XTN) or keeping
    /// (XTN2) the upper half.
    fn vec_narrow(&mut self, size: u32, src: u32, dst: u32, into_high: bool) {
        let mask = narrow_mask(size, into_high);
        if into_high {
            // The source arrives in L_V0, so the preserved destination goes to another local.
            self.getv(dst);
            self.f.ls(L_V1);
            self.f.lg(L_V1);
            self.f.lg(src);
        } else {
            self.f.v128c([0; 16]);
            self.f.lg(src);
        }
        self.f.simd(simd::I8X16_SHUFFLE);
        self.f.body.extend_from_slice(&mask);
        self.setv(dst);
    }

    /// The comparison that says an address is in the first memory, where the access is inline.
    /// wasm names the memory in the instruction, so an access past the first 4 GiB is a call, and a
    /// run with one chunk emits none of this.
    fn chunked_if(&mut self, addr: u32, result: Option<u8>) {
        // One compare against the top of the first chunk, rather than a shift and a wrap: the
        // answer is the same and this is the sequence every access pays.
        self.f.lg(addr);
        self.f.i64c(CHUNK_BYTES as i64 - 1);
        self.f.op(I64_LE_U);
        self.f.op(IF);
        self.f.body.push(result.unwrap_or(0x40));
        self.open += 1;
    }

    fn inline_mem(&mut self, memory: u32, acc: Access) {
        let shape = acc.shape();
        if shape.vector {
            if shape.op == simd::V128_STORE64_LANE || shape.op == simd::V128_STORE32_LANE {
                self.f.simd_mem_lane_at(memory, shape.op, shape.align, 0, 0);
            } else {
                self.f.simd_mem_at(memory, shape.op, shape.align, 0);
            }
        } else {
            self.f.mem_at(memory, shape.op as u8, shape.align, 0);
        }
    }

    /// The value a store carries, pushed inside each branch of the chunk test: a block cannot
    /// reach a value below itself, so the value is read from where it already is rather than
    /// stacked.
    fn push_value(&mut self, value: StoreValue) {
        match value {
            StoreValue::Gpr(r, sf) => self.get(r, sf),
            StoreValue::Vec(local) => {
                self.f.lg(local);
            }
            StoreValue::Lane(local, extract, lane) => {
                self.f.lg(local);
                self.f.simd_lane(extract, lane);
            }
        }
    }

    /// The function that carries this access, when the module has one.
    fn access_fn(&self, acc: Access) -> Option<u32> {
        let id = *self.ids.access.get(acc.index())?;
        if id == 0 {
            None
        } else {
            Some(id)
        }
    }

    fn load_access(&mut self, addr: u32, acc: Access) {
        let shape = acc.shape();
        if let Some(id) = self.access_fn(acc) {
            self.f.lg(addr);
            if self.ids.fault_pc {
                let pc = self.cur_pc as i32;
                self.f.i32c(pc);
            }
            self.f.call(id);
            return;
        }
        if self.layout.chunks == 1 {
            self.check_access(addr, shape.width, false, true);
            self.f.lg(addr);
            self.f.wrap_i64();
            self.inline_mem(0, acc);
            return;
        }
        if self.near {
            self.check_access(addr, shape.width, false, false);
            self.f.lg(addr);
            self.f.wrap_i64();
            self.inline_mem(0, acc);
            return;
        }
        self.chunked_if(addr, Some(shape.value));
        self.check_access(addr, shape.width, false, false);
        self.f.lg(addr);
        self.f.wrap_i64();
        self.inline_mem(0, acc);
        self.f.op(ELSE);
        self.f.lg(addr);
        self.f.i32c(self.cur_pc as i32);
        self.f.call(self.ids.chunks[acc.index()]);
        self.close_if();
    }

    fn store_access(&mut self, addr: u32, acc: Access, value: StoreValue) {
        let shape = acc.shape();
        if let Some(id) = self.access_fn(acc) {
            self.f.lg(addr);
            self.push_value(value);
            if self.ids.fault_pc {
                let pc = self.cur_pc as i32;
                self.f.i32c(pc);
            }
            self.f.call(id);
            return;
        }
        if self.layout.chunks == 1 {
            self.check_access(addr, shape.width, true, true);
            self.f.lg(addr);
            self.f.wrap_i64();
            self.push_value(value);
            self.inline_mem(0, acc);
            return;
        }
        if self.near {
            self.check_access(addr, shape.width, true, false);
            self.f.lg(addr);
            self.f.wrap_i64();
            self.push_value(value);
            self.inline_mem(0, acc);
            return;
        }
        self.chunked_if(addr, None);
        self.check_access(addr, shape.width, true, false);
        self.f.lg(addr);
        self.f.wrap_i64();
        self.push_value(value);
        self.inline_mem(0, acc);
        self.f.op(ELSE);
        self.f.lg(addr);
        self.push_value(value);
        self.f.i32c(self.cur_pc as i32);
        self.f.call(self.ids.chunks[acc.index()]);
        self.close_if();
    }

    fn emit_load(&mut self, addr: u32, size: u32, opc: u32, rt: u32) {
        // opc 2 sign-extends to the full register and opc 3 to 32 bits, which zeroes the top half:
        // an `ldrsb x` whose sign stops at bit 31 puts 0x00000000ffffffff in a register where the
        // guest expects 0xffffffffffffffff, and every index built from it is wrong.
        let (acc, wide) = match (size, opc) {
            (0, 1) => (Access::Load8U, false),
            (1, 1) => (Access::Load16U, false),
            (2, 1) => (Access::Load32, false),
            (3, 1) => (Access::Load64, true),
            (0, 2) => (Access::Load8S64, true),
            (1, 2) => (Access::Load16S64, true),
            (2, 2) => (Access::Load32S64, true),
            (0, 3) => (Access::Load8S32, false),
            (1, 3) => (Access::Load16S32, false),
            _ => unreachable!("load size/opc {size}/{opc}"),
        };
        self.load_access(addr, acc);
        self.set(rt, wide);
    }

    fn emit_store(&mut self, addr: u32, size: u32, rt: u32) {
        let acc = match size {
            0 => Access::Store8,
            1 => Access::Store16,
            2 => Access::Store32,
            _ => Access::Store64,
        };
        // A 32-bit form writes the low half of the register it is given.
        self.store_access(addr, acc, StoreValue::Gpr(rt, size == 3));
    }

    /// An instruction the translator cannot emit. With `allow_undefined` it becomes a trap at the
    /// instruction instead of a refusal, so one run reports every gap rather than the first.
    fn refuse(&mut self, why: String) -> Result<(), String> {
        self.refuse_at(self.cur_pc, why)
    }

    /// The same, for a failure raised somewhere the instruction's own address is not in scope: a
    /// helper returns the error and the block knows which instruction asked for it.
    fn refuse_at(&mut self, pc: u64, why: String) -> Result<(), String> {
        let why = unaddressed(&why).to_string();
        self.unsupported.push((pc, why.clone()));
        if !self.layout.allow_undefined {
            return Err(why);
        }
        self.f.i32c(trap::REFUSED);
        self.f.i64c(pc as i64);
        self.f.i32c(pc as i32);
        self.f.call(self.ids.trap);
        self.f.op(UNREACHABLE);
        Ok(())
    }

    // ---- instructions

    /// The register shadow and the call into the host, before the instruction at `addr` runs.
    /// `state` says whether the register file goes with it: finding a loop that never ends needs
    /// the address alone, and writing all 63 registers at every branch would make the module ten
    /// times the size of the image for it.
    fn emit_trace(&mut self, addr: u64, state: bool) {
        let at = self.f.body.len();
        self.trace_body(addr, state);
        self.bytes.trace += self.f.body.len() - at;
    }

    fn trace_body(&mut self, addr: u64, state: bool) {
        let Some(t) = self.ids.trace else { return };
        if state {
            for r in 0..NR {
                self.f.i32c(SHADOW as i32 + (r as i32) * 8);
                self.f.lg(r);
                self.f.mem(I64_STORE, 3, 0);
            }
            for r in 0..NVEC {
                self.f.i32c((SHADOW_V0 + r as u64 * 16) as i32);
                self.f.lg(NVEC0 + r);
                self.f.simd_mem(simd::V128_STORE, 4, 0);
            }
            self.f.i32c(SHADOW_PC as i32);
            self.f.i32c(addr as i32);
            self.f.mem(I32_STORE, 2, 0);
        }
        self.f.i32c(addr as i32);
        self.f.lg(31);
        self.f.call(t);
    }

    fn emit_insn(&mut self, addr: u64, insn: Insn) -> Result<(), String> {
        self.cur_pc = addr;
        self.narrow = narrows_to_low_half(&insn);
        self.proved = false;
        self.near = false;
        if self.layout.trace && (self.layout.trace_from..self.layout.trace_to).contains(&addr) {
            self.emit_trace(addr, true);
        }
        match insn {
            Insn::Hint => {}
            // The terminator table handles a syscall: it ends the block it is in.
            Insn::Svc => return Err(format!("syscall at 0x{addr:x} is not a block end")),
            Insn::Undefined => return self.refuse(format!("undecoded instruction at 0x{addr:x}")),
            Insn::VecByElement { q, u, size, op, index, rn, rm, rd } => {
                return self.vec_by_element(addr, q, u, size, op, index, rn, rm, rd)
            }
            Insn::Crypto => {
                return self.refuse(format!("the crypto extensions are not translated at 0x{addr:x}"))
            }
            Insn::Sha3 { op, imm6, rn, rm, ra, rd } => {
                match op {
                    Sha3Op::Eor3 => {
                        self.getv(rn);
                        self.getv(rm);
                        self.f.simd(simd::V128_XOR);
                        self.getv(ra);
                        self.f.simd(simd::V128_XOR);
                    }
                    Sha3Op::Bcax => {
                        self.getv(rm);
                        self.getv(ra);
                        self.f.simd(simd::V128_ANDNOT);
                        self.getv(rn);
                        self.f.simd(simd::V128_XOR);
                    }
                    // `xar` rotates the exclusive or of its two sources and `rax1` rotates the
                    // second source alone: the rotate is of one 64-bit lane at a time, and wasm
                    // shifts a vector by a count the same way.
                    Sha3Op::Xar => {
                        self.getv(rn);
                        self.getv(rm);
                        self.f.simd(simd::V128_XOR);
                        self.rotate_right(imm6);
                    }
                    Sha3Op::Rax1 => {
                        self.getv(rm);
                        self.rotate_right(63);
                        self.getv(rn);
                        self.f.simd(simd::V128_XOR);
                    }
                }
                self.setv(rd);
            }
            Insn::Adr { rd, imm } => {
                if rd != 31 {
                    self.f.i64c((addr as i64).wrapping_add(imm));
                    self.f.ls(rd);
                }
            }
            Insn::Adrp { rd, imm } => {
                if rd != 31 {
                    self.f.i64c(((addr & !0xfff) as i64).wrapping_add(imm << 12));
                    self.f.ls(rd);
                }
            }
            Insn::AddSubImm { sf, sub, setflags, shift, imm, rn, rd } => {
                let imm = if shift == 1 { imm << 12 } else { imm };
                let imm = imm & if sf { u64::MAX } else { 0xffff_ffff };
                if setflags {
                    self.get_sp(rn, sf);
                    self.to_i64(sf);
                    self.f.ls(L_T1);
                    self.f.i64c(imm as i64);
                    self.f.ls(L_T2);
                    self.addsub_into_t0(sf, sub);
                    self.flags_addsub(sf, sub);
                    // with S=1 a destination of 31 is XZR, not SP
                    self.store_t0(rd, sf, false);
                } else {
                    self.get_sp(rn, sf);
                    self.push_imm(imm, sf);
                    self.f.op(match (sub, sf) {
                        (true, true) => I64_SUB,
                        (true, false) => I32_SUB,
                        (false, true) => I64_ADD,
                        (false, false) => I32_ADD,
                    });
                    self.set_sp(rd, sf);
                }
            }
            Insn::LogicalImm { sf, opc, imm, rn, rd } => {
                self.get(rn, sf);
                self.push_imm(imm, sf);
                self.f.op(match (opc, sf) {
                    (0 | 3, true) => I64_AND,
                    (0 | 3, false) => I32_AND,
                    (1, true) => I64_OR,
                    (1, false) => I32_OR,
                    (_, true) => I64_XOR,
                    (_, false) => I32_XOR,
                });
                if opc == 3 {
                    self.to_i64(sf);
                    self.f.ls(L_T0);
                    self.flags_logic(sf);
                    self.store_t0(rd, sf, false);
                } else {
                    self.set_sp(rd, sf);
                }
            }
            Insn::MoveWide { sf, opc, hw, imm16, rd } => {
                let mask = if sf { u64::MAX } else { 0xffff_ffff };
                let value = (imm16 << (hw * 16)) & mask;
                match opc {
                    0 => {
                        if rd != 31 {
                            self.f.i64c((!value & mask) as i64);
                            self.f.ls(rd);
                        }
                    }
                    2 => {
                        if rd != 31 {
                            self.f.i64c(value as i64);
                            self.f.ls(rd);
                        }
                    }
                    3 => {
                        if rd != 31 {
                            self.f.lg(rd);
                            self.f.i64c((!(0xffffu64 << (hw * 16)) & mask) as i64);
                            self.f.op(I64_AND);
                            self.f.i64c(value as i64);
                            self.f.op(I64_OR);
                            self.f.ls(rd);
                        }
                    }
                    _ => return Err(format!("unallocated move-wide at 0x{addr:x}")),
                }
            }
            Insn::Bitfield { sf, opc, n, immr, imms, rn, rd } => {
                let w: u32 = if sf { 64 } else { 32 };
                if n != sf as u32 || immr >= w || imms >= w {
                    return Err(format!("invalid bitfield at 0x{addr:x}"));
                }
                // A bitfield move names a field of the source and where it lands. The plain form
                // extracts it from `immr` down to the bottom; the wrapping form, which is what a
                // compiler emits for a shifted field (ubfiz/sbfiz/bfi), takes the low `imms + 1`
                // bits and puts them at the top of the register.
                let (len, pos) = if imms >= immr { (imms - immr + 1, 0) } else { (imms + 1, w - immr) };
                let mask: u64 = if len >= 64 { u64::MAX } else { (1u64 << len) - 1 };
                if rn == 31 {
                    self.f.i64c(0);
                } else {
                    self.f.lg(rn);
                }
                self.mask_w(sf);
                if pos == 0 && immr != 0 {
                    self.f.i64c(immr as i64);
                    self.f.op(I64_SHR_U);
                }
                self.f.i64c(mask as i64);
                self.f.op(I64_AND);
                self.f.ls(L_T0);
                if opc == 0 && len < w {
                    // The extension fills the whole register, so the shift is the register's width:
                    // a 32-bit `sxtb w` still has to reach bit 63 for its result to be negative.
                    let sh = 64 - len;
                    self.f.lg(L_T0);
                    self.f.i64c(sh as i64);
                    self.f.op(I64_SHL);
                    self.f.i64c(sh as i64);
                    self.f.op(I64_SHR_S);
                    self.f.ls(L_T0);
                }
                match opc {
                    0 | 2 => {
                        if rd == 31 {
                            return Ok(());
                        }
                        self.f.lg(L_T0);
                        if pos != 0 {
                            self.f.i64c(pos as i64);
                            self.f.op(I64_SHL);
                        }
                        self.mask_w(sf);
                        self.f.ls(rd);
                    }
                    1 => {
                        if rd == 31 {
                            return Ok(());
                        }
                        // bfi/bfxil: the field replaces the same bits of the destination.
                        let at = if len >= 64 { u64::MAX } else { mask << pos };
                        self.f.lg(rd);
                        self.f.i64c(!at as i64);
                        self.f.op(I64_AND);
                        self.f.lg(L_T0);
                        if pos != 0 {
                            self.f.i64c(pos as i64);
                            self.f.op(I64_SHL);
                        }
                        self.f.op(I64_OR);
                        self.mask_w(sf);
                        self.f.ls(rd);
                    }
                    _ => return Err(format!("unallocated bitfield at 0x{addr:x}")),
                }
            }
            Insn::Extract { sf, rm, lsb, rn, rd } => {
                let w: u32 = if sf { 64 } else { 32 };
                if lsb >= w {
                    return Err(format!("invalid extr at 0x{addr:x}"));
                }
                // The low half of `rn:rm` shifted right: the bits that leave `rm` come back at the
                // top of `rn`, which is why the same register twice is a rotate by immediate. Both
                // operands are narrowed to the instruction's width first, because a 32-bit value
                // shifted up into the high half of the register would lose exactly the bits the
                // rotate is supposed to bring back. Register 31 is the zero register here, so it
                // reads as zero: `extr x, xzr, x, #63` is how OpenSSL's montgomery square brings a
                // carry bit in.
                self.extr_operand(rm, sf);
                if lsb != 0 {
                    self.f.i64c(lsb as i64);
                    self.f.op(I64_SHR_U);
                    self.extr_operand(rn, sf);
                    self.f.i64c((w - lsb) as i64);
                    self.f.op(I64_SHL);
                    self.f.op(I64_OR);
                }
                if rd != 31 {
                    self.mask_w(sf);
                    self.f.ls(rd);
                } else {
                    self.f.op(DROP);
                }
            }
            Insn::OneSource { sf, op, rn, rd } => {
                if rd == 31 {
                    return Ok(());
                }
                match op {
                    4 => {
                        self.get(rn, sf);
                        self.f.op(if sf { I64_CLZ } else { I32_CLZ });
                        self.set(rd, sf);
                    }
                    0 => {
                        self.f.lg(rn);
                        self.f.call(self.ids.rbit64);
                        if !sf {
                            self.f.i64c(32);
                            self.f.op(I64_SHR_U);
                            self.mask_w(false);
                        }
                        self.f.ls(rd);
                    }
                    1 => {
                        let (m1, m2) = if sf {
                            (0x00ff_00ff_00ff_00ffu64, 0xff00_ff00_ff00_ff00u64)
                        } else {
                            (0x00ff_00ffu64, 0xff00_ff00u64)
                        };
                        self.f.lg(rn);
                        self.f.i64c(m1 as i64);
                        self.f.op(I64_AND);
                        self.f.i64c(8);
                        self.f.op(I64_SHL);
                        self.f.lg(rn);
                        self.f.i64c(m2 as i64);
                        self.f.op(I64_AND);
                        self.f.i64c(8);
                        self.f.op(I64_SHR_U);
                        self.f.op(I64_OR);
                        self.mask_w(sf);
                        self.f.ls(rd);
                    }
                    2 => {
                        self.f.lg(rn);
                        if sf {
                            self.f.call(self.ids.bswap64);
                            self.f.i64c(32);
                            self.f.op(I64_ROTL);
                        } else {
                            self.f.call(self.ids.bswap32);
                        }
                        self.f.ls(rd);
                    }
                    3 => {
                        // `rev`: reverse the byte order of the whole register.
                        self.f.lg(rn);
                        self.f.call(if sf { self.ids.bswap64 } else { self.ids.bswap32 });
                        self.f.ls(rd);
                    }
                    5 => {
                        // `cls` counts the leading bits that repeat the sign, so it is `clz` of the
                        // value xor its own sign bit, one less.
                        self.get(rn, sf);
                        self.f.ls(L_T0);
                        self.f.lg(L_T0);
                        self.f.i64c(if sf { 63 } else { 31 });
                        self.f.op(I64_SHR_U);
                        self.f.i64c(1);
                        self.f.op(I64_AND);
                        self.f.ls(L_T1);
                        self.f.i64c(0);
                        self.f.lg(L_T1);
                        self.f.op(I64_SUB);
                        if !sf {
                            self.f.i64c(0xffff_ffff);
                            self.f.op(I64_AND);
                        }
                        self.f.lg(L_T0);
                        self.f.op(I64_XOR);
                        if !sf {
                            self.f.wrap_i64();
                        }
                        self.f.op(if sf { I64_CLZ } else { I32_CLZ });
                        self.to_i64(sf);
                        self.f.i64c(1);
                        self.f.op(I64_SUB);
                        self.set(rd, sf);
                    }
                    _ => return self.refuse(format!("unsupported one-source op {op} at 0x{addr:x}")),
                }
            }
            Insn::Div { sf, signed, rn, rm, rd } => {
                if rf(rd) {
                    if signed {
                        self.get(rn, sf);
                        if !sf {
                            self.f.op(I64_EXTEND_I32_S);
                        }
                        self.get(rm, sf);
                        if !sf {
                            self.f.op(I64_EXTEND_I32_S);
                        }
                        self.f.call(self.ids.sdiv);
                    } else {
                        self.get(rn, sf);
                        self.to_i64(sf);
                        self.get(rm, sf);
                        self.to_i64(sf);
                        self.f.call(self.ids.udiv);
                    }
                    self.mask_w(sf);
                    self.f.ls(rd);
                }
            }
            Insn::ShiftReg { sf, op, rn, rm, rd } => {
                self.get(rn, sf);
                self.get(rm, sf);
                self.f.op(match (op, sf) {
                    (8, true) => I64_SHL,
                    (9, true) => I64_SHR_U,
                    (10, true) => I64_SHR_S,
                    (11, true) => I64_ROTR,
                    (8, false) => I32_SHL,
                    (9, false) => I32_SHR_U,
                    (10, false) => I32_SHR_S,
                    _ => I32_ROTR,
                });
                self.set(rd, sf);
            }
            Insn::MaddMsub { sf, sub, rm, ra, rn, rd } => {
                if sub {
                    self.get(ra, sf);
                    self.get(rn, sf);
                    self.get(rm, sf);
                    self.f.op(if sf { I64_MUL } else { I32_MUL });
                    self.f.op(if sf { I64_SUB } else { I32_SUB });
                } else {
                    self.get(rn, sf);
                    self.get(rm, sf);
                    self.f.op(if sf { I64_MUL } else { I32_MUL });
                    self.get(ra, sf);
                    self.f.op(if sf { I64_ADD } else { I32_ADD });
                }
                self.set(rd, sf);
            }
            Insn::MulLong { signed, sub, rm, ra, rn, rd } => {
                // Widen the 32-bit operands to 64: a mask for unsigned, a shift pair for signed,
                // because the sign-extending wasm opcodes are one instruction each but the shift
                // pair works for both widths without another table.
                let widen = |e: &mut Self| {
                    if signed {
                        e.f.i64c(32);
                        e.f.op(I64_SHL);
                        e.f.i64c(32);
                        e.f.op(I64_SHR_S);
                    } else {
                        e.f.i64c(0xffff_ffff);
                        e.f.op(I64_AND);
                    }
                };
                self.get(rn, true);
                widen(self);
                self.f.ls(L_T1);
                self.get(rm, true);
                widen(self);
                self.f.ls(L_T2);
                self.f.lg(L_T1);
                self.f.lg(L_T2);
                self.f.op(I64_MUL);
                self.f.ls(L_T0);
                self.get(ra, true);
                self.f.lg(L_T0);
                self.f.op(if sub { I64_SUB } else { I64_ADD });
                self.set(rd, true);
            }
            Insn::MulHigh { sf, signed, rn, rm, rd } => {
                if !sf {
                    return Err(format!("smulh/umulh only exist in 64-bit form at 0x{addr:x}"));
                }
                if rd != 31 {
                    self.f.lg(rn);
                    self.f.lg(rm);
                    self.f.call(if signed { self.ids.smulh } else { self.ids.umulh });
                    self.f.ls(rd);
                }
            }
            Insn::AddSubReg { sf, sub, setflags, shift, amount, rm, rn, rd } => {
                if setflags {
                    self.get(rn, sf);
                    self.to_i64(sf);
                    self.f.ls(L_T1);
                    self.push_shifted(rm, shift, amount, sf);
                    self.to_i64(sf);
                    self.f.ls(L_T2);
                    self.addsub_into_t0(sf, sub);
                    self.flags_addsub(sf, sub);
                    self.store_t0(rd, sf, false);
                } else {
                    self.get(rn, sf);
                    self.push_shifted(rm, shift, amount, sf);
                    self.f.op(if sub { if sf { I64_SUB } else { I32_SUB } } else if sf { I64_ADD } else { I32_ADD });
                    self.set(rd, sf);
                }
            }
            Insn::AddSubExt { sf, sub, setflags, extend, amount, rm, rn, rd } => {
                if setflags {
                    self.get_sp(rn, sf);
                    self.to_i64(sf);
                    self.f.ls(L_T1);
                    self.push_extended(rm, extend);
                    if amount != 0 {
                        self.f.i64c(amount as i64);
                        self.f.op(I64_SHL);
                    }
                    self.f.ls(L_T2);
                    self.addsub_into_t0(sf, sub);
                    self.flags_addsub(sf, sub);
                    self.store_t0(rd, sf, false);
                } else {
                    self.get_sp(rn, sf);
                    self.to_i64(sf);
                    self.push_extended(rm, extend);
                    if amount != 0 {
                        self.f.i64c(amount as i64);
                        self.f.op(I64_SHL);
                    }
                    self.f.op(if sub { I64_SUB } else { I64_ADD });
                    self.mask_w(sf);
                    // The result is already a zero-extended 64-bit value, so storing it needs no
                    // widening: set_sp would ask for an i32 that the mask has already cleared.
                    self.f.ls(if rd == 31 { 31 } else { rd });
                }
            }
            Insn::AddSubCarry { sf, sub, setflags, rm, rn, rd } => {
                if rd == 31 && !setflags {
                    return Ok(());
                }
                let wmask = self.width_mask(sf);
                // T1 = a, T4 = b original, T2 = operand (inverted for sbc), T3 = carry in
                self.get(rn, sf);
                self.to_i64(sf);
                self.f.ls(L_T1);
                self.get(rm, sf);
                self.to_i64(sf);
                self.f.ls(L_T4);
                self.f.lg(L_T4);
                if sub {
                    self.f.i64c(wmask);
                    self.f.op(I64_XOR);
                }
                self.f.ls(L_T2);
                self.f.lg(32);
                self.f.i64c(1);
                self.f.op(I64_SHR_U);
                self.f.i64c(1);
                self.f.op(I64_AND);
                self.f.ls(L_T3);
                // T0 = partial = a + b
                self.addsub_into_t0(sf, false);
                // carry out = (partial < a) | (res < partial), res = (partial + carry) & mask
                self.f.lg(L_T0);
                self.f.lg(L_T1);
                self.f.op(I64_LT_U);
                self.f.lg(L_T0);
                self.f.lg(L_T3);
                self.f.op(I64_ADD);
                self.mask_w(sf);
                self.f.ls(L_T2); // res temporarily in T2
                self.f.lg(L_T2);
                self.f.lg(L_T0);
                self.f.op(I64_LT_U);
                self.f.op(I32_OR);
                self.f.op(I64_EXTEND_I32_U);
                self.f.ls(L_T3); // carry out
                // The result moves to T0, where the store reads it whatever the flags wanted: the
                // formulas take T1 and T2 for the two operands, and T2 is where the result was.
                self.f.lg(L_T2);
                self.f.ls(L_T0);
                if setflags {
                    self.f.lg(L_T4);
                    self.f.ls(L_T2);
                    self.flags_addsub(sf, sub);
                    // overwrite C with the two-step carry
                    self.f.lg(32);
                    self.f.i64c(!2);
                    self.f.op(I64_AND);
                    self.f.lg(L_T3);
                    self.f.i64c(1);
                    self.f.op(I64_SHL);
                    self.f.op(I64_OR);
                    self.f.ls(32);
                }
                if rd != 31 {
                    self.f.lg(L_T0);
                    self.mask_w(sf);
                    self.f.ls(rd);
                }
            }
            Insn::LogicalReg { sf, opc, invert, shift, amount, rm, rn, rd } => {
                self.get(rn, sf);
                self.push_shifted(rm, shift, amount, sf);
                if invert {
                    self.push_imm(self.width_mask(sf) as u64, sf);
                    self.f.op(if sf { I64_XOR } else { I32_XOR });
                }
                self.f.op(match (opc, sf) {
                    (0 | 3, true) => I64_AND,
                    (0 | 3, false) => I32_AND,
                    (1, true) => I64_OR,
                    (1, false) => I32_OR,
                    (_, true) => I64_XOR,
                    (_, false) => I32_XOR,
                });
                if opc == 3 {
                    self.to_i64(sf);
                    self.f.ls(L_T0);
                    self.flags_logic(sf);
                    self.store_t0(rd, sf, false);
                } else {
                    self.set(rd, sf);
                }
            }
            Insn::CondSelect { sf, op2, rm, cond, rn, rd } => {
                if rd == 31 {
                    return Ok(());
                }

                self.push_cond(cond);
                self.f.op(IF);
                self.f.body.push(if sf { I64 } else { I32 });
                self.get(rn, sf);
                self.f.op(ELSE);
                match op2 {
                    1 => {
                        // csinc adds one, which only looks like an or for an even operand.
                        self.get(rm, sf);
                        self.push_imm(1, sf);
                        self.f.op(if sf { I64_ADD } else { I32_ADD });
                    }
                    2 => {
                        self.get(rm, sf);
                        self.push_imm(self.width_mask(sf) as u64, sf);
                        self.f.op(if sf { I64_XOR } else { I32_XOR });
                    }
                    3 => {
                        // csneg is zero minus the operand, so the zero goes on the stack first.
                        self.push_imm(0, sf);
                        self.get(rm, sf);
                        self.f.op(if sf { I64_SUB } else { I32_SUB });
                    }
                    _ => self.get(rm, sf),
                }
                self.f.end();
                self.set(rd, sf);
            }
            Insn::CondCompare { sf, sub, reg, rm_or_imm, nzcv, cond, rn } => {
                self.push_cond(cond);
                self.open_if();
                self.get(rn, sf);
                self.to_i64(sf);
                self.f.ls(L_T1);
                if reg {
                    self.get(rm_or_imm, sf);
                    self.to_i64(sf);
                    self.f.ls(L_T2);
                } else {
                    self.f.i64c(rm_or_imm as i64);
                    self.f.ls(L_T2);
                }
                self.addsub_into_t0(sf, sub);
                self.flags_addsub(sf, sub);
                self.f.op(ELSE);
                self.f.i64c(nzcv as i64);
                self.f.ls(32);
                self.f.end();
                self.open -= 1;
            }
            Insn::LoadStore { size, is_load, opc, mode, offset, rn, rt, rm, option, scaled } => {
                let mut writeback = None;
                match mode {
                    LsMode::Unsigned | LsMode::Unscaled => self.addr_base_off(rn, offset),
                    LsMode::PreIndex => {
                        self.addr_base_off(rn, offset);
                        writeback = Some(0i64);
                    }
                    LsMode::PostIndex => {
                        self.addr_base_off(rn, 0);
                        writeback = Some(offset);
                    }
                    LsMode::Register => self.addr_base_reg(rn, rm, option, scaled, size),
                }
                if is_load {
                    self.emit_load(L_T1, size, opc, rt);
                } else {
                    self.emit_store(L_T1, size, rt);
                }
                if let Some(extra) = writeback {
                    self.f.lg(L_T1);
                    if extra != 0 {
                        self.f.i64c(extra);
                        self.f.op(I64_ADD);
                    }
                    if rn == 31 {
                        self.f.ls(31);
                    } else {
                        self.f.ls(rn);
                    }
                }
            }
            Insn::LoadStorePair { is_load, mode, offset, rn, rt, rt2, width, signed_word } => {
                let base_off = if mode == PairMode::PostIndex { 0 } else { offset };
                self.proved = self.frame.sealed
                    && rn == 31
                    && self.frame.deltas[self.block]
                        .is_some_and(|d| covered(d, base_off, 2 * (width as u64 / 8)));
                self.near = self.near_base(rn, 2);
                self.addr_base_off(rn, base_off);
                let elem = (width / 8) as i64;
                self.emit_load_or_store_pair(is_load, width, signed_word, L_T1, rt);
                self.f.lg(L_T1);
                self.f.i64c(elem);
                self.f.op(I64_ADD);
                self.f.ls(L_T2);
                self.emit_load_or_store_pair(is_load, width, signed_word, L_T2, rt2);
                match mode {
                    PairMode::Offset => {}
                    PairMode::PreIndex => {
                        self.f.lg(L_T1);
                        if rn == 31 {
                            self.f.ls(31);
                        } else {
                            self.f.ls(rn);
                        }
                    }
                    PairMode::PostIndex => {
                        self.f.lg(L_T1);
                        self.f.i64c(offset);
                        self.f.op(I64_ADD);
                        if rn == 31 {
                            self.f.ls(31);
                        } else {
                            self.f.ls(rn);
                        }
                    }
                }
            }
            Insn::Literal { sf, offset, rt } => {
                let target = (addr as i64 + offset) as u64;
                self.f.i64c(target as i64);
                self.f.ls(L_T1);
                self.emit_load(L_T1, if sf { 3 } else { 2 }, 1, rt);
            }
            Insn::VecLiteral { bytes, offset, rt } => {
                let target = (addr as i64 + offset) as u64;
                self.f.i64c(target as i64);
                self.f.ls(L_T1);
                let acc = match bytes {
                    4 => Access::VLoad32,
                    8 => Access::VLoad64,
                    _ => Access::VLoad128,
                };
                self.load_access(L_T1, acc);
                self.setv(rt);
            }
            Insn::CacheOp => {}
            Insn::MsrSys { reg, rn } => match reg {
                SysReg::Nzcv => {
                    // The architectural register holds N,Z,C,V in bits 31:28; the emitter packs the
                    // same four flags into bits 3:0, so the two differ by a shift and nothing else.
                    if rn == 31 {
                        self.f.i64c(0);
                    } else {
                        self.f.lg(rn);
                        self.f.i64c(28);
                        self.f.op(I64_SHR_U);
                    }
                    self.f.ls(32);
                }
                SysReg::TpidrEl0 | SysReg::TpidrroEl0 => {
                    self.f.i32c(SHADOW_TP as i32);
                    if rn == 31 {
                        self.f.i64c(0);
                    } else {
                        self.f.lg(rn);
                    }
                    self.f.mem(I64_STORE, 3, 0);
                }
                // FPCR and FPSR are stored so a read returns what was written. Only FPCR has a
                // reader: it is the guest's rounding mode, denormal flushing and default NaN.
                SysReg::Fpcr | SysReg::Fpsr => {
                    let at = if reg == SysReg::Fpcr { SHADOW_FPCR } else { SHADOW_FPSR };
                    self.f.i32c(at as i32);
                    if rn == 31 {
                        self.f.i64c(0);
                    } else {
                        self.f.lg(rn);
                    }
                    self.f.mem(I64_STORE, 3, 0);
                    if reg == SysReg::Fpcr {
                        self.f.i32c(at as i32);
                        self.f.mem(I32_LOAD, 2, 0);
                        self.f.gs(G_FPCR);
                    }
                }
                _ => {}
            },
            Insn::MrsSys { reg, rd } => {
                match reg {
                    SysReg::Nzcv => {
                        self.f.lg(32);
                        self.f.i64c(28);
                        self.f.op(I64_SHL);
                    }
                    SysReg::Fpcr | SysReg::Fpsr => {
                        let at = if reg == SysReg::Fpcr { SHADOW_FPCR } else { SHADOW_FPSR };
                        self.f.i32c(at as i32);
                        self.f.mem(I64_LOAD, 3, 0);
                    }
                    SysReg::CtrEl0 => {
                        self.f.i64c(CTR_EL0_VALUE as i64);
                    }
                    SysReg::DczidEl0 => {
                        self.f.i64c(DCZID_EL0_VALUE as i64);
                    }
                    SysReg::MidrEl1 => {
                        self.f.i64c(MIDR_EL1_VALUE as i64);
                    }
                    SysReg::MpidrEl1 => {
                        self.f.i64c(0x8000_0000);
                    }
                    SysReg::CntvctEl0 => {
                        self.f.i64c(0);
                    }
                    SysReg::TpidrEl0 | SysReg::TpidrroEl0 => {
                        self.f.i32c(SHADOW_TP as i32);
                        self.f.mem(I64_LOAD, 3, 0);
                    }
                    SysReg::IdAa64Pfr0 => {
                        self.f.i64c(ID_AA64PFR0_VALUE as i64);
                    }
                    SysReg::IdAa64Isar0 => {
                        self.f.i64c(ID_AA64ISAR0_VALUE as i64);
                    }
                    SysReg::Unknown => {
                        let why = "mrs of an unknown system register".to_string();
                        self.unsupported.push((addr, why.clone()));
                        if !self.layout.allow_undefined {
                            return Err(why);
                        }
                        self.f.i64c(0);
                    }
                }
                if rd != 31 {
                    self.f.ls(rd);
                } else {
                    self.f.op(DROP);
                }
            }
            Insn::Brk => {
                // A breakpoint is how a guest reaches a debugger, and with none there the trap
                // report is the debugger.
                self.f.i32c(trap::REFUSED);
                self.f.i64c(addr as i64);
                self.f.i32c(addr as i32);
                self.f.call(self.ids.trap);
                self.f.op(UNREACHABLE);
            }

            Insn::VecLoadStore { width, is_load, mode, offset, rn, rt, rm, option, scaled } => {
                let mut writeback = None;
                match mode {
                    LsMode::Unsigned | LsMode::Unscaled => self.addr_base_off(rn, offset),
                    LsMode::PreIndex => {
                        self.addr_base_off(rn, offset);
                        writeback = Some(0i64);
                    }
                    LsMode::PostIndex => {
                        self.addr_base_off(rn, 0);
                        writeback = Some(offset);
                    }
                    LsMode::Register => {
                        self.addr_base_reg(rn, rm, option, scaled, width.trailing_zeros())
                    }
                }
                if is_load {
                    self.vload(width, L_T1, rt);
                } else {
                    self.vstore(width, L_T1, rt);
                }
                if let Some(extra) = writeback {
                    self.writeback(rn, L_T1, extra);
                }
            }
            Insn::VecLoadStorePair { width, is_load, mode, offset, rn, rt, rt2 } => {
                let base_off = if mode == PairMode::PostIndex { 0 } else { offset };
                self.addr_base_off(rn, base_off);
                self.f.lg(L_T1);
                self.f.ls(L_T2);
                let step = width as i64;
                if is_load {
                    self.vload(width, L_T1, rt);
                    self.f.lg(L_T2);
                    self.f.i64c(step);
                    self.f.op(I64_ADD);
                    self.f.ls(L_T1);
                    self.vload(width, L_T1, rt2);
                } else {
                    self.vstore(width, L_T1, rt);
                    self.f.lg(L_T2);
                    self.f.i64c(step);
                    self.f.op(I64_ADD);
                    self.f.ls(L_T1);
                    self.vstore(width, L_T1, rt2);
                }
                match mode {
                    // L_T2 holds the address the pair was accessed at, so a pre-indexed writeback
                    // is that address and a post-indexed one is the address plus the offset.
                    PairMode::PostIndex => self.writeback(rn, L_T2, offset),
                    PairMode::PreIndex => {
                        self.f.lg(L_T2);
                        self.f.ls(rn);
                    }
                    PairMode::Offset => {}
                }
            }
            Insn::VecLd1 { is_load, count, q, post, rn, rt } => {
                let step: u32 = if q { 16 } else { 8 };
                self.addr_base_off(rn, 0);
                self.f.lg(L_T1);
                self.f.ls(L_T2);
                for i in 0..count {
                    if i > 0 {
                        self.f.lg(L_T1);
                        self.f.i64c(step as i64);
                        self.f.op(I64_ADD);
                        self.f.ls(L_T1);
                    }
                    let r = (rt + i) % 32;
                    if is_load {
                        self.vload(step, L_T1, r);
                    } else {
                        self.vstore(step, L_T1, r);
                    }
                }
                if let Some(index) = post {
                    match index {
                        PostIndex::Imm(imm) => self.writeback(rn, L_T2, imm),
                        PostIndex::Reg(r) => {
                            self.f.lg(L_T2);
                            self.get(r, true);
                            self.f.op(I64_ADD);
                            self.f.ls(rn);
                        }
                    }
                }
            }
            Insn::VecStruct { is_load, count, e, lanes, q, post, rn, rt } => {
                let bytes = if q { 16 } else { 8 };
                self.addr_base_off(rn, 0);
                self.f.lg(L_T1);
                self.f.ls(L_T2);
                if is_load {
                    // The host's bytes are interleaved, so each register is gathered out of every
                    // one of them. They are read into the scratch locals first: the registers they
                    // belong to are the destination of the gather.
                    for s in 0..count {
                        if s > 0 {
                            self.f.lg(L_T1);
                            self.f.i64c(bytes as i64);
                            self.f.op(I64_ADD);
                            self.f.ls(L_T1);
                        }
                        self.vload_local(bytes, L_T1, L_V0 + s);
                    }
                    for i in 0..count {
                        for pair in 0..count.div_ceil(2) {
                            let (mask, keep) = struct_load_mask(count, lanes, e, i, pair, bytes);
                            let a = L_V0 + pair * 2;
                            let b = if pair * 2 + 1 < count { L_V0 + pair * 2 + 1 } else { a };
                            self.shuffle(a, b, mask);
                            if keep.iter().any(|&k| k == 0) {
                                self.f.v128c(keep);
                                self.f.simd(simd::V128_AND);
                            }
                            // Straight into the register, not through `setv`: that is where the
                            // 64-bit forms zero the top half, and its temporary is one of the
                            // scratch locals the structure is still being gathered out of. The
                            // masks leave the lanes above the register's own bytes zero anyway.
                            if pair == 0 {
                                self.f.ls(NVEC0 + (rt + i) % 32);
                            } else {
                                self.getv((rt + i) % 32);
                                self.f.simd(simd::V128_OR);
                                self.f.ls(NVEC0 + (rt + i) % 32);
                            }
                        }
                    }
                } else {
                    self.f.lg(L_T1);
                    self.f.ls(L_T3);
                    for p in 0..count {
                        for pair in 0..count.div_ceil(2) {
                            let (mask, keep) = struct_store_mask(count, e, p, pair, bytes);
                            let a = NVEC0 + (rt + pair * 2) % 32;
                            let b = NVEC0 + (rt + pair * 2 + 1) % 32;
                            self.shuffle(a, b, mask);
                            if keep.iter().any(|&k| k == 0) {
                                self.f.v128c(keep);
                                self.f.simd(simd::V128_AND);
                            }
                            if pair == 0 {
                                self.f.ls(L_V0);
                            } else {
                                self.f.lg(L_V0);
                                self.f.simd(simd::V128_OR);
                                self.f.ls(L_V0);
                            }
                        }
                        self.vstore_local(bytes, L_T3, L_V0);
                        if p + 1 < count {
                            self.f.lg(L_T3);
                            self.f.i64c(bytes as i64);
                            self.f.op(I64_ADD);
                            self.f.ls(L_T3);
                        }
                    }
                }
                if let Some(index) = post {
                    match index {
                        PostIndex::Imm(imm) => self.writeback(rn, L_T2, imm),
                        PostIndex::Reg(r) => {
                            self.f.lg(L_T2);
                            self.get(r, true);
                            self.f.op(I64_ADD);
                            self.f.ls(rn);
                        }
                    }
                }
            }
            Insn::VecLane { is_load, nregs, size, index, post, rn, rt } => {
                let ebytes = 1u32 << size;
                let index = index as u8;
                self.addr_base_off(rn, 0);
                self.f.lg(L_T1);
                self.f.ls(L_T2);
                for i in 0..nregs {
                    if i > 0 {
                        self.f.lg(L_T1);
                        self.f.i64c(ebytes as i64);
                        self.f.op(I64_ADD);
                        self.f.ls(L_T1);
                    }
                    let r = (rt + i) % 32;
                    if is_load {
                        // The register goes on the stack first, and the lane the scalar lands in is
                        // the one thing this form adds.
                        let (acc, replace) = match size {
                            0 => (Access::Load8U, simd::I8X16_REPLACE_LANE),
                            1 => (Access::Load16U, simd::I16X8_REPLACE_LANE),
                            2 => (Access::Load32, simd::I32X4_REPLACE_LANE),
                            _ => (Access::Load64, simd::I64X2_REPLACE_LANE),
                        };
                        self.getv(r);
                        self.load_access(L_T1, acc);
                        self.f.simd_lane(replace, index);
                        self.setv(r);
                    } else {
                        let (extract, acc) = match size {
                            0 => (simd::I8X16_EXTRACT_LANE_U, Access::Store8),
                            1 => (simd::I16X8_EXTRACT_LANE_U, Access::Store16),
                            2 => (simd::I32X4_EXTRACT_LANE, Access::Store32),
                            _ => (simd::I64X2_EXTRACT_LANE, Access::Store64),
                        };
                        self.store_access(L_T1, acc, StoreValue::Lane(NVEC0 + r, extract, index));
                    }
                }
                if let Some(index) = post {
                    match index {
                        PostIndex::Imm(imm) => self.writeback(rn, L_T2, imm),
                        PostIndex::Reg(r) => {
                            self.f.lg(L_T2);
                            self.get(r, true);
                            self.f.op(I64_ADD);
                            self.f.ls(rn);
                        }
                    }
                }
            }
            Insn::VecLd1r { q, nregs, size, post, rn, rt } => {
                let bits = 8u32 << size;
                let bytes = i64::from(bits / 8);
                let acc = match bits {
                    8 => Access::VLoad8Splat,
                    16 => Access::VLoad16Splat,
                    32 => Access::VLoad32Splat,
                    _ => Access::VLoad64Splat,
                };
                self.addr_base_off(rn, 0);
                self.f.lg(L_T1);
                self.f.ls(L_T2);
                for i in 0..nregs {
                    // Each destination replicates the element at its own offset from the address.
                    self.addr_base_off(rn, i as i64 * bytes);
                    self.load_access(L_T1, acc);
                    if !q {
                        self.f.v128c(low_half_mask());
                        self.f.simd(simd::V128_AND);
                    }
                    self.setv((rt + i) & 31);
                }
                if let Some(index) = post {
                    match index {
                        PostIndex::Imm(imm) => self.writeback(rn, L_T2, imm),
                        PostIndex::Reg(r) => {
                            self.f.lg(L_T2);
                            self.get(r, true);
                            self.f.op(I64_ADD);
                            self.f.ls(rn);
                        }
                    }
                }
            }
            Insn::VecModImm { q, op, cmode, imm8, rd } => {
                // An odd cmode below the masking-shift forms is the same lane layout as the even one
                // under it, but the immediate is combined with the destination: `orr` keeps the bits
                // it names and `bic` clears them, where `movi` writes the immediate on its own.
                if cmode & 1 != 0 && (cmode >> 1) < 0b110 {
                    let mask = modified_immediate(q, false, cmode & !1, imm8);
                    self.getv(rd);
                    self.f.v128c(mask);
                    self.f.simd(if op { simd::V128_ANDNOT } else { simd::V128_OR });
                    self.setv(rd);
                } else if cmode == 0b1111 && op {
                    // `fmov v.4s, #imm` and `fmov v.2d, #imm`: the eight-bit FP immediate, once per
                    // lane, widened to the lane width the Q bit picks.
                    let (lane, lanes) = (vfp_expand_imm(imm8, if q { 64 } else { 32 }), 2);
                    let mut bytes = [0u8; 16];
                    let width = 16 / lanes;
                    for i in 0..lanes {
                        bytes[i * width..i * width + width]
                            .copy_from_slice(&lane.to_le_bytes()[..width]);
                    }
                    self.f.v128c(bytes);
                    self.setv(rd);
                } else {
                    let bytes = modified_immediate(q, op, cmode, imm8);
                    self.f.v128c(bytes);
                    self.setv(rd);
                }
            }
            Insn::VecThreeSame { q, u, size, op, rn, rm, rd } => {
                let _ = q;
                match (u, size, op) {
                    (false, 0, 0b00011) => self.vec3(rn, rm, rd, simd::V128_AND),
                    (false, 1, 0b00011) => {
                        self.savev(rm, L_V0);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_NOT);
                        self.f.ls(L_V0);
                        self.getv(rn);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_AND);
                        self.setv(rd);
                    }
                    (false, 2, 0b00011) => self.vec3(rn, rm, rd, simd::V128_OR),
                    (false, 3, 0b00011) => {
                        self.savev(rm, L_V0);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_NOT);
                        self.f.ls(L_V0);
                        self.getv(rn);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_OR);
                        self.setv(rd);
                    }
                    (true, 0, 0b00011) => self.vec3(rn, rm, rd, simd::V128_XOR),
                    (true, 1, 0b00011) => {
                        self.getv(rn);
                        self.getv(rm);
                        self.getv(rd);
                        self.f.simd(simd::V128_BITSELECT);
                        self.setv(rd);
                    }
                    (true, 2, 0b00011) => {
                        self.getv(rn);
                        self.getv(rd);
                        self.getv(rm);
                        self.f.simd(simd::V128_BITSELECT);
                        self.setv(rd);
                    }
                    (true, 3, 0b00011) => {
                        self.getv(rd);
                        self.getv(rn);
                        self.getv(rm);
                        self.f.simd(simd::V128_BITSELECT);
                        self.setv(rd);
                    }
                    (false, _, 0b10000) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]) {
                            self.vec3(rn, rm, rd, o);
                        } else {
                            return self.refuse(format!("unsupported vector add at 0x{addr:x}"));
                        }
                    }
                    // sqadd/uqadd and sqsub/uqsub are the same two opcodes with the U bit choosing
                    // signed or unsigned saturation. wasm saturates eight and sixteen bit lanes
                    // only, and those are what a compiler emits for the wider ones.
                    (_, _, 0b00001) | (_, _, 0b00101) => {
                        let add = op == 0b00001;
                        let o = match (size, u) {
                            (0, false) if add => simd::I8X16_ADD_SAT_S,
                            (0, true) if add => simd::I8X16_ADD_SAT_U,
                            (1, false) if add => simd::I16X8_ADD_SAT_S,
                            (1, true) if add => simd::I16X8_ADD_SAT_U,
                            (0, false) => simd::I8X16_SUB_SAT_S,
                            (0, true) => simd::I8X16_SUB_SAT_U,
                            (1, false) => simd::I16X8_SUB_SAT_S,
                            (1, true) => simd::I16X8_SUB_SAT_U,
                            _ => {
                                return self.refuse(format!(
                                    "saturating {} of a lane wider than sixteen bits at 0x{addr:x}",
                                    if add { "add" } else { "sub" }
                                ));
                            }
                        };
                        self.vec3(rn, rm, rd, o);
                    }
                    (true, _, 0b10000) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_SUB, simd::I16X8_SUB, simd::I32X4_SUB, simd::I64X2_SUB]) {
                            self.vec3(rn, rm, rd, o);
                        } else {
                            return self.refuse(format!("unsupported vector sub at 0x{addr:x}"));
                        }
                    }
                    (false, 0, 0b10011) => {
                        self.byte_mul(rn, rm, L_V0);
                        self.f.lg(L_V0);
                        self.setv(rd);
                    }
                    (false, 1, 0b10011) => self.vec3(rn, rm, rd, simd::I16X8_MUL),
                    (false, 2, 0b10011) => self.vec3(rn, rm, rd, simd::I32X4_MUL),
                    (false, 3, 0b10011) => self.vec3(rn, rm, rd, simd::I64X2_MUL),
                    (false, _, 0b10010) => {
                        let add = self.lanes_op(size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]);
                        let mul = self.lanes_op(size, [simd::I16X8_MUL, simd::I16X8_MUL, simd::I32X4_MUL, simd::I64X2_MUL]);
                        let (Some(a), Some(m)) = (add, mul) else {
                            return self.refuse(format!("unsupported mla at 0x{addr:x}"));
                        };
                        if size == 0 {
                            self.byte_mul(rn, rm, L_V1);
                            self.getv(rd);
                            self.f.lg(L_V1);
                        } else {
                            self.getv(rn);
                            self.getv(rm);
                            self.f.simd(m);
                            self.getv(rd);
                        }
                        self.f.simd(a);
                        self.setv(rd);
                    }
                    (true, _, 0b10010) => {
                        let sub = self.lanes_op(size, [simd::I8X16_SUB, simd::I16X8_SUB, simd::I32X4_SUB, simd::I64X2_SUB]);
                        let mul = self.lanes_op(size, [simd::I16X8_MUL, simd::I16X8_MUL, simd::I32X4_MUL, simd::I64X2_MUL]);
                        let (Some(sub), Some(m)) = (sub, mul) else {
                            return self.refuse(format!("unsupported mls at 0x{addr:x}"));
                        };
                        // mls is rd - rn*rm: the destination is the minuend.
                        self.getv(rd);
                        if size == 0 {
                            self.byte_mul(rn, rm, L_V1);
                            self.f.lg(L_V1);
                        } else {
                            self.getv(rn);
                            self.getv(rm);
                            self.f.simd(m);
                        }
                        self.f.simd(sub);
                        self.setv(rd);
                    }
                    (true, _, 0b10001) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_EQ, simd::I16X8_EQ, simd::I32X4_EQ, simd::I64X2_EQ]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (false, _, 0b10001) => {
                        // cmtst: (a & b) != 0, lane by lane.
                        let and = simd::V128_AND;
                        let eq = self.lanes_op(size, [simd::I8X16_EQ, simd::I16X8_EQ, simd::I32X4_EQ, simd::I64X2_EQ]);
                        let Some(eq) = eq else { return self.refuse(format!("unsupported cmtst at 0x{addr:x}")); };
                        self.getv(rn);
                        self.getv(rm);
                        self.f.simd(and);
                        self.f.v128c([0; 16]);
                        self.f.simd(eq);
                        self.f.simd(simd::V128_NOT);
                        self.setv(rd);
                    }
                    (false, _, 0b00110) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_GT_S, simd::I16X8_GT_S, simd::I32X4_GT_S, simd::I64X2_GT_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (true, 3, 0b00110) => self.vec_cmp_64_unsigned(rn, rm, rd, true),
                    (true, _, 0b00110) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_GT_U, simd::I16X8_GT_U, simd::I32X4_GT_U, simd::I64X2_GT_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (false, _, 0b00111) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_GE_S, simd::I16X8_GE_S, simd::I32X4_GE_S, simd::I64X2_GT_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (true, 3, 0b00111) => self.vec_cmp_64_unsigned(rn, rm, rd, false),
                    (true, _, 0b00111) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_GE_U, simd::I16X8_GE_U, simd::I32X4_GE_U, simd::I64X2_GE_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (_, _, 0b01000) => return self.vec_shift_by_lane(addr, size, u, rn, rm, rd),
                    (false, _, 0b01100) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_S, simd::I16X8_MAX_S, simd::I32X4_MAX_S, simd::I8X16_MAX_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (true, _, 0b01100) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_U, simd::I16X8_MAX_U, simd::I32X4_MAX_U, simd::I8X16_MAX_U]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (false, _, 0b01101) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_S, simd::I16X8_MIN_S, simd::I32X4_MIN_S, simd::I8X16_MIN_S]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (true, _, 0b01101) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_U, simd::I16X8_MIN_U, simd::I32X4_MIN_U, simd::I8X16_MIN_U]) {
                            self.vec3(rn, rm, rd, o);
                        }
                    }
                    (true, _, 0b10100) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_U, simd::I16X8_MAX_U, simd::I32X4_MAX_U, simd::I8X16_MAX_U]) {
                            self.vec_pairwise(size, o, rn, rm, rd);
                        }
                    }
                    (false, _, 0b10100) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_S, simd::I16X8_MAX_S, simd::I32X4_MAX_S, simd::I8X16_MAX_S]) {
                            self.vec_pairwise(size, o, rn, rm, rd);
                        }
                    }
                    (true, _, 0b10101) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_U, simd::I16X8_MIN_U, simd::I32X4_MIN_U, simd::I8X16_MIN_U]) {
                            self.vec_pairwise(size, o, rn, rm, rd);
                        }
                    }
                    (false, _, 0b10101) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_S, simd::I16X8_MIN_S, simd::I32X4_MIN_S, simd::I8X16_MIN_S]) {
                            self.vec_pairwise(size, o, rn, rm, rd);
                        }
                    }
                    (false, _, 0b10111) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]) {
                            self.vec_pairwise(size, o, rn, rm, rd);
                        }
                    }
                    // The pairwise forms of the FP group: the lane pairs of the two sources, added
                    // or compared. The same opcodes as the elementwise ones, with the U bit set, and
                    // without the lane width in the size field - bit 1 is the min half of min/max.
                    (true, _, 0b11010) if size < 2 => {
                        let (even, odd) = fp_pair_masks(if size & 1 == 1 { 8 } else { 4 }, if !q { 2 } else if size & 1 == 1 { 2 } else { 4 });
                        self.shuffle(NVEC0 + rn, NVEC0 + rm, even);
                        self.f.ls(L_V0);
                        self.shuffle(NVEC0 + rn, NVEC0 + rm, odd);
                        self.f.ls(L_V1);
                        self.f.lg(L_V0);
                        self.f.lg(L_V1);
                        self.f.simd(if size & 1 == 1 { simd::F64X2_ADD } else { simd::F32X4_ADD });
                        self.setv(rd);
                    }
                    (true, _, 0b11110) => {
                        let (even, odd) = fp_pair_masks(if size & 1 == 1 { 8 } else { 4 }, if size & 2 != 0 || q { 4 } else { 2 });
                        self.shuffle(NVEC0 + rn, NVEC0 + rm, even);
                        self.f.ls(L_V0);
                        self.shuffle(NVEC0 + rn, NVEC0 + rm, odd);
                        self.f.ls(L_V1);
                        self.minmax_into(size & 1 == 1, size & 2 == 0, false);
                        self.f.lg(L_V2);
                        self.setv(rd);
                    }
                    // The FP comparisons of this group. Bit 0 of `size` is the lane type and bit 1
                    // chooses within the pairs, so the opcode and that bit name the comparison: the
                    // U bit takes fcmeq to fcmge and fcmge to fcmgt. `facge` and `facgt` are the
                    // same two comparisons of the absolute values, one opcode up.
                    (false, _, 0b11100) => {
                        let double = size & 1 == 1;
                        let eq = if double { simd::F64X2_EQ } else { simd::F32X4_EQ };
                        self.vec_cmp_fp(rn, rm, rd, double, eq, false);
                    }
                    (true, _, 0b11100) | (true, _, 0b11101) => {
                        let double = size & 1 == 1;
                        let cmp = match (size & 2 == 0, double) {
                            (true, false) => simd::F32X4_GE,
                            (true, true) => simd::F64X2_GE,
                            (false, false) => simd::F32X4_GT,
                            (false, true) => simd::F64X2_GT,
                        };
                        self.vec_cmp_fp(rn, rm, rd, double, cmp, op == 0b11101);
                    }
                    // The FP group. Bit 22 is the lane type and bit 23 the low bit of the opcode
                    // where the operation has a pair, so the size field carries both: an odd size
                    // is double, and the pairs (add/sub, mla/mls) take the second when it is set.
                    // fmax/fmin and their `nm` pair: the larger or the smaller of the two, and the
                    // one that is not a NaN where only one of them is.
                    (false, _, 0b11110) | (false, _, 0b11000) => {
                        let double = size & 1 == 1;
                        self.vec_minmax(rn, rm, rd, double, size & 2 == 0, op == 0b11000);
                        self.vec_fixup_reg(rd, double);
                    }
                    (false, 0 | 1, 0b11010) => {
                        let add = if size & 1 == 1 { simd::F64X2_ADD } else { simd::F32X4_ADD };
                        self.vec3_fp(rn, rm, rd, size & 1 == 1, add, &[])
                    }
                    (false, 2 | 3, 0b11010) => {
                        let sub = if size & 1 == 1 { simd::F64X2_SUB } else { simd::F32X4_SUB };
                        self.vec3_fp(rn, rm, rd, size & 1 == 1, sub, &[])
                    }
                    (true, 2 | 3, 0b11010) => {
                        // fabd: the absolute value of the difference.
                        let double = size & 1 == 1;
                        let sub = if double { simd::F64X2_SUB } else { simd::F32X4_SUB };
                        let abs = if double { simd::F64X2_ABS } else { simd::F32X4_ABS };
                        self.vec3_fp(rn, rm, rd, double, sub, &[abs]);
                    }
                    (false, 0 | 1, 0b11011) | (true, 0 | 1, 0b11011) => {
                        // fmul and fmulx, which differ only for zero times infinity.
                        let mul = if size & 1 == 1 { simd::F64X2_MUL } else { simd::F32X4_MUL };
                        self.vec3_fp(rn, rm, rd, size & 1 == 1, mul, &[])
                    }
                    (true, 0 | 1, 0b11111) => {
                        let div = if size & 1 == 1 { simd::F64X2_DIV } else { simd::F32X4_DIV };
                        self.vec3_fp(rn, rm, rd, size & 1 == 1, div, &[])
                    }
                    (false, 0 | 1, 0b11001) | (false, 2 | 3, 0b11001) => {
                        // fmla and fmls multiply into the destination rather than into a product of
                        // its own, so the rounding of the sum is the one place they differ from a
                        // separate multiply and add.
                        let add = if size & 1 == 1 { simd::F64X2_ADD } else { simd::F32X4_ADD };
                        let op = if size & 2 != 0 {
                            if size & 1 == 1 { simd::F64X2_SUB } else { simd::F32X4_SUB }
                        } else {
                            add
                        };
                        self.vec_mac_fp(rn, rm, rd, size & 1 == 1, op);
                    }
                    _ => return self.refuse(format!("unsupported vector operation {op:05b} u={u} size={size} at 0x{addr:x}")),
                }
            }
            Insn::VecTwoMisc { q, u, size, op, rn, rd, marker } => {
                // The half precision group reuses these opcodes with bits 20:17 set. Nothing here
                // advertises fp16, so its forms are refused rather than read as the wide ones.
                if marker != 0 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                match (u, size, op) {
                    (false, 1, 0b10110) => {
                        // fcvtn / fcvtn2: two doubles narrowed to two singles, in the low half or
                        // above the ones the destination keeps. Half precision is the size 0 form.
                        // The demote is exactly what the instruction does at the default mode
                        // with neither bit set; anything else takes the lanes one at a time.
                        self.fpcr_rmode();
                        self.f.op(I32_EQZ);
                        self.fpcr_flag(FPCR_FZ | FPCR_DN);
                        self.f.op(I32_EQZ);
                        self.f.op(I32_AND);
                        self.f.op(IF);
                        self.f.body.push(V128);
                        self.getv(rn);
                        self.f.simd(simd::F32X4_DEMOTE_F64X2_ZERO);
                        self.f.op(ELSE);
                        self.f.v128c([0; 16]);
                        for lane in 0..2 {
                            self.getv(rn);
                            self.f.simd_lane(simd::F64X2_EXTRACT_LANE, lane);
                            self.fp_flush(true);
                            self.f.ls(L_F0);
                            self.fp_narrow();
                            self.fp_fixup(false);
                            self.f.simd_lane(simd::F32X4_REPLACE_LANE, lane);
                        }
                        self.f.end();
                        if q {
                            self.f.ls(L_V1);
                            self.getv(rd);
                            self.f.lg(L_V1);
                            self.f.simd(simd::I8X16_SHUFFLE);
                            self.f.body.extend_from_slice(&[
                                0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23,
                            ]);
                        }
                        self.setv(rd);
                    }
                    (false, 1, 0b10111) => {
                        // fcvtl / fcvtl2: two singles widened to two doubles, from the low half of
                        // the source or from the high one. The whole destination is written.
                        self.getv(rn);
                        if q {
                            self.f.ls(L_V1);
                            self.shuffle(L_V1, L_V1, swap_halves_mask());
                        }
                        self.f.simd(simd::F64X2_PROMOTE_LOW_F32X4);
                        self.setv(rd);
                    }
                    (false, _, 0b10010) => {
                        // xtn / xtn2
                        self.getv(rn);
                        self.f.ls(L_V0);
                        self.vec_narrow(size, L_V0, rd, q);
                    }
                    (true, _, 0b00101) => self.vec2(rn, rd, simd::V128_NOT),
                    (false, 0, 0b00101) => self.vec2(rn, rd, simd::I8X16_POPCNT),
                    (false, _, 0b01011) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_ABS, simd::I16X8_ABS, simd::I32X4_ABS, simd::I64X2_ABS]) {
                            self.vec2(rn, rd, o);
                        }
                    }
                    (true, _, 0b01011) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_NEG, simd::I16X8_NEG, simd::I32X4_NEG, simd::I64X2_NEG]) {
                            self.vec2(rn, rd, o);
                        }
                    }
                    // The integer comparisons against zero: the U bit takes cmgt to cmge and cmeq to
                    // cmle, and cmlt has no U form. A lane compares signed with a zero of its own
                    // width, so cmlt is the strict one - a lane that is zero is not less than it.
                    (u, _, 0b01000) => {
                        let ops = if u {
                            [simd::I8X16_GE_S, simd::I16X8_GE_S, simd::I32X4_GE_S, simd::I64X2_GE_S]
                        } else {
                            [simd::I8X16_GT_S, simd::I16X8_GT_S, simd::I32X4_GT_S, simd::I64X2_GT_S]
                        };
                        if let Some(o) = self.lanes_op(size, ops) {
                            self.getv(rn);
                            self.f.v128c([0; 16]);
                            self.f.simd(o);
                            self.setv(rd);
                        }
                    }
                    (u, _, 0b01001) => {
                        let ops = if u {
                            [simd::I8X16_LE_S, simd::I16X8_LE_S, simd::I32X4_LE_S, simd::I64X2_LE_S]
                        } else {
                            [simd::I8X16_EQ, simd::I16X8_EQ, simd::I32X4_EQ, simd::I64X2_EQ]
                        };
                        if let Some(o) = self.lanes_op(size, ops) {
                            self.getv(rn);
                            self.f.v128c([0; 16]);
                            self.f.simd(o);
                            self.setv(rd);
                        }
                    }
                    (false, _, 0b01010) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_LT_S, simd::I16X8_LT_S, simd::I32X4_LT_S, simd::I64X2_LT_S]) {
                            self.getv(rn);
                            self.f.v128c([0; 16]);
                            self.f.simd(o);
                            self.setv(rd);
                        }
                    }
                    (false, _, 0b00000) => {
                        // rev64: reverse the elements within each 64-bit half.
                        let mask = rev64_mask(size);
                        self.getv(rn);
                        self.f.ls(L_V0);
                        self.shuffle(L_V0, L_V0, mask);
                        self.setv(rd);
                    }
                    (true, _, 0b00000) => {
                        // rev32: bytes reverse within every 4-byte group, halfwords swap within it.
                        let mask = if size == 0 { rev_group_mask(4) } else { swap_halfword_mask() };
                        self.getv(rn);
                        self.f.ls(L_V0);
                        self.shuffle(L_V0, L_V0, mask);
                        self.setv(rd);
                    }
                    (false, 0, 0b00001) => {
                        // rev16 on bytes: swap the bytes of every 16-bit element.
                        let mask = rev_group_mask(2);
                        self.getv(rn);
                        self.f.ls(L_V0);
                        self.shuffle(L_V0, L_V0, mask);
                        self.setv(rd);
                    }
                    // The FP forms of the two-register group, whose type field has bit 23 set.
                    (false, 2 | 3, 0b01111) => {
                        // fabs: clear the sign bit of every lane.
                        self.getv(rn);
                        self.f.v128c(sign_mask(size & 1 == 1));
                        self.f.simd(simd::V128_ANDNOT);
                        self.setv(rd);
                    }
                    (true, 2 | 3, 0b01111) => {
                        // fneg: flip it. A NaN keeps its payload, which is what the instruction does.
                        self.getv(rn);
                        self.f.v128c(sign_mask(size & 1 == 1));
                        self.f.simd(simd::V128_XOR);
                        self.setv(rd);
                    }
                    (true, 2 | 3, 0b11111) => {
                        let double = size & 1 == 1;
                        let sqrt = if double { simd::F64X2_SQRT } else { simd::F32X4_SQRT };
                        self.vec2_fp(rn, rd, double, sqrt);
                    }
                    // The rounding family: to integral, in the mode the opcode names. Bit 23 picks
                    // the second of each mode's pair and bit 22 is the lane width, which is why
                    // `frintp` reads as `frintn` one lane width up until both bits are taken.
                    (u, _, 0b11000) | (u, _, 0b11001) => {
                        let double = size & 1 == 1;
                        let upper = size & 2 != 0;
                        if u && op == 0b11000 && !upper {
                            // frinta: ties away from zero, which wasm has no form of.
                            self.vec_round_away(rn, rd, double);
                        } else if u && op == 0b11001 {
                            // frintx and frinti round to an integral value in the mode FPCR holds.
                            self.getv(rn);
                            self.fpcr_round(
                                V128,
                                L_V0,
                                true,
                                if double {
                                    [
                                        simd::F64X2_NEAREST,
                                        simd::F64X2_CEIL,
                                        simd::F64X2_FLOOR,
                                        simd::F64X2_TRUNC,
                                    ]
                                } else {
                                    [
                                        simd::F32X4_NEAREST,
                                        simd::F32X4_CEIL,
                                        simd::F32X4_FLOOR,
                                        simd::F32X4_TRUNC,
                                    ]
                                },
                            );
                            self.setv(rd);
                            self.vec_fixup_reg(rd, double);
                        } else {
                            let (narrow, wide) = match (u, op, upper) {
                                (false, 0b11000, false) => (simd::F32X4_NEAREST, simd::F64X2_NEAREST),
                                (false, 0b11000, true) => (simd::F32X4_CEIL, simd::F64X2_CEIL),
                                (false, 0b11001, false) => (simd::F32X4_FLOOR, simd::F64X2_FLOOR),
                                (false, 0b11001, true) => (simd::F32X4_TRUNC, simd::F64X2_TRUNC),
                                _ => {
                                    return self.refuse(format!(
                                        "unsupported rounding u={u} size={size} op={op:05b} at 0x{addr:x}"
                                    ))
                                }
                            };
                            self.vec2(rn, rd, if double { wide } else { narrow });
                        }
                    }
                    // The conversions between an integer vector and a float one, which only the
                    // 4s and 2d widths have: the 2d form has no wasm equivalent, so its two lanes
                    // convert one at a time.
                    (false, 0, 0b11101) => {
                        self.getv(rn);
                        self.f.simd(simd::F32X4_CONVERT_I32X4_S);
                        self.setv(rd);
                    }
                    (true, 0, 0b11101) => {
                        self.getv(rn);
                        self.f.simd(simd::F32X4_CONVERT_I32X4_U);
                        self.setv(rd);
                    }
                    (false, 1, 0b11101) | (true, 1, 0b11101) => {
                        self.f.v128c([0; 16]);
                        for lane in 0..2 {
                            self.getv(rn);
                            self.f.simd_lane(simd::I64X2_EXTRACT_LANE, lane);
                            self.f.op(if u { F64_CONVERT_I64_U } else { F64_CONVERT_I64_S });
                            self.f.simd_lane(simd::F64X2_REPLACE_LANE, lane);
                        }
                        self.setv(rd);
                    }
                    // sadalp/uaddlp: the pairs of one lane width added into the next one up.
                    (u, 0..=1, 0b00010) => {
                        let op = if u {
                            self.lanes_op(size, [
                                simd::I16X8_EXTADD_PAIRWISE_I8X16_U,
                                simd::I32X4_EXTADD_PAIRWISE_I16X8_U,
                                0,
                                0,
                            ])
                        } else {
                            self.lanes_op(size, [
                                simd::I16X8_EXTADD_PAIRWISE_I8X16_S,
                                simd::I32X4_EXTADD_PAIRWISE_I16X8_S,
                                0,
                                0,
                            ])
                        };
                        let op = op.ok_or_else(|| format!("bad pairwise add at 0x{addr:x}"))?;
                        self.vec2(rn, rd, op);
                    }
                    // The 4s to 2d form has no pairwise widening in wasm: the two halves widen to
                    // 64-bit lanes and the even lanes are added to the odd ones. A 64-bit form
                    // leaves its second lane to the narrowing `setv` does, whatever the high half
                    // of the source held.
                    (u, _, 0b00010) => {
                        let (lo, hi) = if u {
                            (simd::I64X2_EXTEND_LOW_I32X4_U, simd::I64X2_EXTEND_HIGH_I32X4_U)
                        } else {
                            (simd::I64X2_EXTEND_LOW_I32X4_S, simd::I64X2_EXTEND_HIGH_I32X4_S)
                        };
                        self.getv(rn);
                        self.f.simd(lo);
                        self.f.ls(L_V0);
                        self.getv(rn);
                        self.f.simd(hi);
                        self.f.ls(L_V1);
                        self.shuffle(L_V0, L_V1, [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23]);
                        self.shuffle(L_V0, L_V1, [8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 29, 30, 31]);
                        self.f.simd(simd::I64X2_ADD);
                        self.setv(rd);
                    }
                    // sadalp/uadalp: the pairwise sums of the source's lanes, widened, added to
                    // the ones the destination holds. Gathering the even lanes into the low half
                    // and the odd ones the same way puts the two members of every pair in one
                    // lane each, and the sum of them is the pair's.
                    (u, 0..=2, 0b00110) => {
                        let (widen, add) = match (size, u) {
                            (0, false) => (simd::I16X8_EXTEND_LOW_I8X16_S, simd::I16X8_ADD),
                            (0, true) => (simd::I16X8_EXTEND_LOW_I8X16_U, simd::I16X8_ADD),
                            (1, false) => (simd::I32X4_EXTEND_LOW_I16X8_S, simd::I32X4_ADD),
                            (1, true) => (simd::I32X4_EXTEND_LOW_I16X8_U, simd::I32X4_ADD),
                            (_, false) => (simd::I64X2_EXTEND_LOW_I32X4_S, simd::I64X2_ADD),
                            (_, true) => (simd::I64X2_EXTEND_LOW_I32X4_U, simd::I64X2_ADD),
                        };
                        let (even, odd) = pair_masks_low(size);
                        self.shuffle(NVEC0 + rn, NVEC0 + rn, even);
                        self.f.simd(widen);
                        self.f.ls(L_V0);
                        self.shuffle(NVEC0 + rn, NVEC0 + rn, odd);
                        self.f.simd(widen);
                        self.f.ls(L_V1);
                        self.f.lg(L_V0);
                        self.f.lg(L_V1);
                        self.f.simd(add);
                        self.getv(rd);
                        self.f.simd(add);
                        self.setv(rd);
                    }
                    (true, 0..=2, 0b10011) => {
                        // shll: widen one half of the source and shift it up by the width of the
                        // destination's lanes, which is what the alias of ushll by the element size
                        // means. The widened bits fall off the top, so whether the widening kept
                        // the sign is not visible.
                        let widen = match (size, q) {
                            (0, false) => simd::I16X8_EXTEND_LOW_I8X16_U,
                            (0, true) => simd::I16X8_EXTEND_HIGH_I8X16_U,
                            (1, false) => simd::I32X4_EXTEND_LOW_I16X8_U,
                            (1, true) => simd::I32X4_EXTEND_HIGH_I16X8_U,
                            (2, false) => simd::I64X2_EXTEND_LOW_I32X4_U,
                            _ => simd::I64X2_EXTEND_HIGH_I32X4_U,
                        };
                        let shl = self
                            .lanes_op(size, [simd::I16X8_SHL, simd::I32X4_SHL, simd::I64X2_SHL, simd::I64X2_SHL])
                            .ok_or_else(|| format!("bad widening shift at 0x{addr:x}"))?;
                        self.getv(rn);
                        self.f.simd(widen);
                        self.f.i32c(8 << size);
                        self.f.simd(shl);
                        self.setv(rd);
                    }
                    // A float compared against zero, lane by lane: `size` is 2 or 3 here, with bit 0
                    // the lane type, and the opcode and the U bit name the comparison.
                    (_, 2 | 3, 0b01100) | (_, 2 | 3, 0b01101) | (false, 2 | 3, 0b01110) => {
                        let double = size & 1 == 1;
                        let cmp = match (op, u, double) {
                            (0b01100, false, false) => simd::F32X4_GT,
                            (0b01100, false, true) => simd::F64X2_GT,
                            (0b01100, true, false) => simd::F32X4_GE,
                            (0b01100, true, true) => simd::F64X2_GE,
                            (0b01101, false, false) => simd::F32X4_EQ,
                            (0b01101, false, true) => simd::F64X2_EQ,
                            (0b01101, true, false) => simd::F32X4_LE,
                            (0b01101, true, true) => simd::F64X2_LE,
                            (_, false, false) => simd::F32X4_LT,
                            (_, false, true) => simd::F64X2_LT,
                            _ => unreachable!(),
                        };
                        self.vec_cmp_fp_zero(rn, rd, double, cmp);
                    }
                    // Float to integer, lane by lane. The opcode and bit 1 of `size` name the
                    // rounding, bit 0 the lane type, and the U bit the range it saturates into.
                    (u, _, 0b11010) | (u, _, 0b11011) => {
                        let double = size & 1 == 1;
                        let round = match (op, size & 2 == 0, double) {
                            (0b11010, true, false) => Some(simd::F32X4_NEAREST),
                            (0b11010, true, true) => Some(simd::F64X2_NEAREST),
                            (0b11010, false, false) => Some(simd::F32X4_CEIL),
                            (0b11010, false, true) => Some(simd::F64X2_CEIL),
                            (0b11011, false, _) => None,
                            (_, _, false) => Some(simd::F32X4_FLOOR),
                            (_, _, true) => Some(simd::F64X2_FLOOR),
                        };
                        self.vec_fp_to_int(rn, rd, double, round, u);
                    }
                    (false, 0..=1, 0b11100) => {
                        // fcvtas: the nearest integer, ties away from zero, which wasm has no
                        // rounding of.
                        return self.refuse(format!("rounding away from zero at 0x{addr:x}"));
                    }
                    _ => return self.refuse(format!("unsupported two-register vector op {op:05b} u={u} size={size} at 0x{addr:x}")),
                }
            }
            Insn::VecAcross { q, u, size, op, rn, rd } => {
                let _ = q;
                match (u, op) {
                    (false, 0b11011) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]) {
                            self.vec_across(size, o, rn, rd);
                        }
                    }
                    (false, 0b01010) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_S, simd::I16X8_MAX_S, simd::I32X4_MAX_S, simd::I8X16_MAX_S]) {
                            self.vec_across(size, o, rn, rd);
                        }
                    }
                    (true, 0b01010) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MAX_U, simd::I16X8_MAX_U, simd::I32X4_MAX_U, simd::I8X16_MAX_U]) {
                            self.vec_across(size, o, rn, rd);
                        }
                    }
                    (false, 0b11010) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_S, simd::I16X8_MIN_S, simd::I32X4_MIN_S, simd::I8X16_MIN_S]) {
                            self.vec_across(size, o, rn, rd);
                        }
                    }
                    (true, 0b11010) => {
                        if let Some(o) = self.lanes_op(size, [simd::I8X16_MIN_U, simd::I16X8_MIN_U, simd::I32X4_MIN_U, simd::I8X16_MIN_U]) {
                            self.vec_across(size, o, rn, rd);
                        }
                    }
                    // fmaxp/fminp and the nm pair, from two lanes or four. Bit 0 of the size field
                    // is the lane width, bit 1 the choice between the two of each pair.
                    (true, 0b01111) => self.vec_across_fp(rn, rd, size & 1 == 1, size & 2 == 0),
                    // faddp: the lanes added.
                    (true, 0b01101) => self.vec_across_fp_add(rn, rd, size & 1 == 1),
                    // saddlv/uaddlv: the lanes summed into one twice as wide, so the source widens
                    // first, its two halves are added together, and the sum reduces at that width.
                    (_, 0b00011) => {
                        let (low, high, add) = match (size, u) {
                            (0, false) => (simd::I16X8_EXTEND_LOW_I8X16_S, simd::I16X8_EXTEND_HIGH_I8X16_S, simd::I16X8_ADD),
                            (0, true) => (simd::I16X8_EXTEND_LOW_I8X16_U, simd::I16X8_EXTEND_HIGH_I8X16_U, simd::I16X8_ADD),
                            (1, false) => (simd::I32X4_EXTEND_LOW_I16X8_S, simd::I32X4_EXTEND_HIGH_I16X8_S, simd::I32X4_ADD),
                            (1, true) => (simd::I32X4_EXTEND_LOW_I16X8_U, simd::I32X4_EXTEND_HIGH_I16X8_U, simd::I32X4_ADD),
                            (2, false) => (simd::I64X2_EXTEND_LOW_I32X4_S, simd::I64X2_EXTEND_HIGH_I32X4_S, simd::I64X2_ADD),
                            (2, true) => (simd::I64X2_EXTEND_LOW_I32X4_U, simd::I64X2_EXTEND_HIGH_I32X4_U, simd::I64X2_ADD),
                            _ => return self.refuse(format!("add across lanes into 128-bit lanes at 0x{addr:x}")),
                        };
                        self.getv(rn);
                        self.f.simd(low);
                        self.f.ls(L_V0);
                        self.getv(rn);
                        self.f.simd(high);
                        self.f.lg(L_V0);
                        self.f.simd(add);
                        self.setv(SCRATCH_V);
                        self.vec_across(size + 1, add, SCRATCH_V, rd);
                    }
                    _ => return self.refuse(format!("unsupported across-lane op {op:05b} u={u} at 0x{addr:x}")),
                }
            }
            Insn::VecThreeDiff { q, u, size, op, rn, rm, rd } => {
                // saddl/ssubl widen both sources into lanes as wide as the destination's and add or
                // subtract them; saddw/ssubw widen one source and accumulate it into the
                // destination, which is already that wide. Opcode bit 2 subtracts, bit 1 says the
                // source alone widens, and the q bit takes the high half of a source.
                if op & 0b11001 == 0 {
                    let widen = match (size, q, u) {
                        (0, false, false) => simd::I16X8_EXTEND_LOW_I8X16_S,
                        (0, true, false) => simd::I16X8_EXTEND_HIGH_I8X16_S,
                        (0, false, true) => simd::I16X8_EXTEND_LOW_I8X16_U,
                        (0, true, true) => simd::I16X8_EXTEND_HIGH_I8X16_U,
                        (1, false, false) => simd::I32X4_EXTEND_LOW_I16X8_S,
                        (1, true, false) => simd::I32X4_EXTEND_HIGH_I16X8_S,
                        (1, false, true) => simd::I32X4_EXTEND_LOW_I16X8_U,
                        (1, true, true) => simd::I32X4_EXTEND_HIGH_I16X8_U,
                        (2, false, false) => simd::I64X2_EXTEND_LOW_I32X4_S,
                        (2, true, false) => simd::I64X2_EXTEND_HIGH_I32X4_S,
                        (2, false, true) => simd::I64X2_EXTEND_LOW_I32X4_U,
                        (2, true, true) => simd::I64X2_EXTEND_HIGH_I32X4_U,
                        _ => return self.refuse(format!("widening of size {size} at 0x{addr:x}")),
                    };
                    let acc = match (size, op & 0b00100 != 0) {
                        (0, false) => simd::I16X8_ADD,
                        (0, true) => simd::I16X8_SUB,
                        (1, false) => simd::I32X4_ADD,
                        (1, true) => simd::I32X4_SUB,
                        (_, false) => simd::I64X2_ADD,
                        (_, true) => simd::I64X2_SUB,
                    };
                    self.getv(rm);
                    self.f.simd(widen);
                    self.f.ls(L_V0);
                    self.getv(rn);
                    if op & 0b00010 == 0 {
                        self.f.simd(widen);
                    }
                    self.f.lg(L_V0);
                    self.f.simd(acc);
                    self.setv(rd);
                    return Ok(());
                }

                // The long multiplies: half-width lanes multiply into full-width ones. opcode bit
                // 3 is what says the destination is overwritten rather than added to, which is the
                // whole of the difference between umull and umlal; bit 2 subtracts instead of
                // adding. The q bit takes the high half of each source, the way the `2` suffix
                // says, and the destination is the whole register whatever q says.
                if op & 0b10011 == 0b10000 {
                    let high = q;
                    let accumulate = op & 0b01000 == 0;
                    let sub = op & 0b00100 != 0;
                    let (mul, acc) = match (size, high, u) {
                        (1, false, false) => (simd::I32X4_EXTMUL_LOW_I16X8_S, simd::I32X4_ADD),
                        (1, true, false) => (simd::I32X4_EXTMUL_HIGH_I16X8_S, simd::I32X4_ADD),
                        (1, false, true) => (simd::I32X4_EXTMUL_LOW_I16X8_U, simd::I32X4_ADD),
                        (1, true, true) => (simd::I32X4_EXTMUL_HIGH_I16X8_U, simd::I32X4_ADD),
                        (2, false, false) => (simd::I64X2_EXTMUL_LOW_I32X4_S, simd::I64X2_ADD),
                        (2, true, false) => (simd::I64X2_EXTMUL_HIGH_I32X4_S, simd::I64X2_ADD),
                        (2, false, true) => (simd::I64X2_EXTMUL_LOW_I32X4_U, simd::I64X2_ADD),
                        (2, true, true) => (simd::I64X2_EXTMUL_HIGH_I32X4_U, simd::I64X2_ADD),
                        _ => {
                            return self.refuse(format!(
                                "long multiply of size {size} at 0x{addr:x}"
                            ))
                        }
                    };
                    let acc = match (sub, size) {
                        (false, _) => acc,
                        (true, 1) => simd::I32X4_SUB,
                        (true, _) => simd::I64X2_SUB,
                    };
                    self.getv(rn);
                    self.getv(rm);
                    self.f.simd(mul);
                    if accumulate {
                        self.f.ls(L_V0);
                        self.getv(rd);
                        self.f.lg(L_V0);
                        self.f.simd(acc);
                    }
                    self.setv(rd);
                    return Ok(());
                }
                match (u, op) {
                    (false, 0b01000) | (true, 0b01000) => {
                        // addhn / raddhn: add, take the high half of each lane.
                        let half = size + 1;
                        let add = self.lanes_op(half, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD])
                            .ok_or_else(|| format!("unsupported addhn at 0x{addr:x}"))?;
                        self.getv(rn);
                        self.getv(rm);
                        self.f.simd(add);
                        self.f.ls(L_V0);
                        let mask = high_half_mask(half);
                        self.f.v128c([0; 16]);
                        self.f.lg(L_V0);
                        self.f.simd(simd::I8X16_SHUFFLE);
                        self.f.body.extend_from_slice(&mask);
                        self.setv(rd);
                        if u {
                            // raddhn rounds by adding half of the discarded bits first; the rounding
                            // is folded in by the caller's idiom closely enough only for exact halves,
                            // so it is refused rather than mistranslated.
                            return self.refuse(format!("raddhn is not translated (0x{addr:x})"));
                        }
                    }
                    _ => return self.refuse(format!("unsupported three-different op {op:05b} at 0x{addr:x}")),
                }
            }

            Insn::VecShiftImm { q, u, immh, immb, op, rn, rd } => {
                let _ = q;
                let size = 31 - immh.leading_zeros(); // 0 for 8-bit lanes through 3 for 64-bit
                let esize = 8u32 << size;
                let immhb = (immh << 3) | immb;
                let rshift = (2 * esize).wrapping_sub(immhb) as u32;
                let lshift = immhb.wrapping_sub(esize) as u32;
                let shr = self.lanes_op(size, [simd::I8X16_SHR_U, simd::I16X8_SHR_U, simd::I32X4_SHR_U, simd::I64X2_SHR_U]);
                let shr_s = self.lanes_op(size, [simd::I8X16_SHR_S, simd::I16X8_SHR_S, simd::I32X4_SHR_S, simd::I64X2_SHR_S]);
                let shl = self.lanes_op(size, [simd::I8X16_SHL, simd::I16X8_SHL, simd::I32X4_SHL, simd::I64X2_SHL]);
                let add = self.lanes_op(size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]);
                match op {
                    0b00000 => {
                        let o = if u { shr } else { shr_s }.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?;
                        self.getv(rn);
                        self.f.i32c(rshift as i32);
                        self.f.simd(o);
                        self.setv(rd);
                    }
                    0b00010 => {
                        // usra/ssra: accumulate the shifted value into the destination.
                        let o = if u { shr } else { shr_s }.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?;
                        let a = add.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?;
                        self.getv(rn);
                        self.f.i32c(rshift as i32);
                        self.f.simd(o);
                        self.f.ls(L_V0);
                        self.getv(rd);
                        self.f.lg(L_V0);
                        self.f.simd(a);
                        self.setv(rd);
                    }
                    0b01010 => {
                        if u {
                            // sli: keep the destination's low bits, take the shift from the source.
                            self.getv(rn);
                            self.f.i32c(lshift as i32);
                            self.f.simd(shl.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?);
                            self.f.ls(L_V0);
                            self.getv(rd);
                            self.f.v128c(low_bits_mask(esize, lshift));
                            self.f.simd(simd::V128_AND);
                            self.f.lg(L_V0);
                            self.f.simd(simd::V128_OR);
                            self.setv(rd);
                        } else {
                            self.getv(rn);
                            self.f.i32c(lshift as i32);
                            self.f.simd(shl.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?);
                            self.setv(rd);
                        }
                    }
                    0b01000 => {
                        // sri: the shifted source fills the low bits of the result, the top bits of
                        // the destination stay.
                        self.getv(rn);
                        self.f.i32c(rshift as i32);
                        self.f.simd(shr.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?);
                        self.f.ls(L_V0);
                        self.getv(rd);
                        self.f.v128c(high_bits_mask(esize, esize - rshift));
                        self.f.simd(simd::V128_AND);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_OR);
                        self.setv(rd);
                    }
                    0b10000 | 0b10001 => {
                        // shrn/rshrn: shift then narrow, taking the low half of each lane.
                        let src_size = size + 1;
                        let o = if u {
                            self.lanes_op(src_size, [simd::I8X16_SHR_U, simd::I16X8_SHR_U, simd::I32X4_SHR_U, simd::I64X2_SHR_U])
                        } else {
                            self.lanes_op(src_size, [simd::I8X16_SHR_S, simd::I16X8_SHR_S, simd::I32X4_SHR_S, simd::I64X2_SHR_S])
                        };
                        let add_wide = self.lanes_op(src_size, [simd::I8X16_ADD, simd::I16X8_ADD, simd::I32X4_ADD, simd::I64X2_ADD]);
                        let o = o.ok_or_else(|| format!("bad narrowing shift at 0x{addr:x}"))?;
                        self.getv(rn);
                        if op == 0b10001 {
                            let round = 1u64 << (rshift - 1);
                            self.f.v128c(round_mask(8 << src_size, round));
                            self.f.simd(add_wide.ok_or_else(|| format!("bad shift at 0x{addr:x}"))?);
                        }
                        self.f.i32c(rshift as i32);
                        self.f.simd(o);
                        self.f.ls(L_V0);
                        self.vec_narrow(size, L_V0, rd, false);
                    }
                    0b10100 => {
                        // sshll/ushll widen one half of the source, and the q bit, which is what
                        // the `2` suffix says, picks the high half.
                        let low_u = [
                            simd::I16X8_EXTEND_LOW_I8X16_U,
                            simd::I32X4_EXTEND_LOW_I16X8_U,
                            simd::I64X2_EXTEND_LOW_I32X4_U,
                            simd::I64X2_EXTEND_LOW_I32X4_U,
                        ];
                        let high_u = [
                            simd::I16X8_EXTEND_HIGH_I8X16_U,
                            simd::I32X4_EXTEND_HIGH_I16X8_U,
                            simd::I64X2_EXTEND_HIGH_I32X4_U,
                            simd::I64X2_EXTEND_HIGH_I32X4_U,
                        ];
                        let low_s = [
                            simd::I16X8_EXTEND_LOW_I8X16_S,
                            simd::I32X4_EXTEND_LOW_I16X8_S,
                            simd::I64X2_EXTEND_LOW_I32X4_S,
                            simd::I64X2_EXTEND_LOW_I32X4_S,
                        ];
                        let high_s = [
                            simd::I16X8_EXTEND_HIGH_I8X16_S,
                            simd::I32X4_EXTEND_HIGH_I16X8_S,
                            simd::I64X2_EXTEND_HIGH_I32X4_S,
                            simd::I64X2_EXTEND_HIGH_I32X4_S,
                        ];
                        let wide = match (u, q) {
                            (true, false) => self.lanes_op(size, low_u),
                            (true, true) => self.lanes_op(size, high_u),
                            (false, false) => self.lanes_op(size, low_s),
                            (false, true) => self.lanes_op(size, high_s),
                        };
                        let wide = wide.ok_or_else(|| format!("bad widening shift at 0x{addr:x}"))?;
                        let shl_wide = self.lanes_op(size, [simd::I16X8_SHL, simd::I32X4_SHL, simd::I64X2_SHL, simd::I64X2_SHL]);
                        self.getv(rn);
                        self.f.simd(wide);
                        if lshift != 0 {
                            self.f.i32c(lshift as i32);
                            self.f.simd(shl_wide.ok_or_else(|| format!("bad widening shift at 0x{addr:x}"))?);
                        }
                        self.setv(rd);
                    }
                    _ => return self.refuse(format!("unsupported shift-immediate op {op:05b} at 0x{addr:x}")),
                }
            }
            Insn::ScalarShift { u, op, imm, rn, rd } => {
                let right = 128u32.wrapping_sub(imm);
                let left = imm.wrapping_sub(64);
                let shr = if u { simd::I64X2_SHR_U } else { simd::I64X2_SHR_S };
                // The shifted source, rounded first when the form asks for it: the bias is half a
                // unit in the last place of the result.
                let shift_in = |this: &mut Self, round: bool| {
                    this.getv(rn);
                    if round {
                        this.f.v128c(round_mask(64, 1u64 << (right - 1)));
                        this.f.simd(simd::I64X2_ADD);
                    }
                    this.f.i32c(right as i32);
                    this.f.simd(shr);
                };
                match op {
                    0b000001 => {
                        shift_in(self, false);
                        self.setv(rd);
                    }
                    0b001001 => {
                        shift_in(self, true);
                        self.setv(rd);
                    }
                    0b000101 | 0b001101 => {
                        let round = op == 0b001101;
                        shift_in(self, round);
                        self.f.ls(L_V0);
                        self.getv(rd);
                        self.f.lg(L_V0);
                        self.f.simd(simd::I64X2_ADD);
                        self.setv(rd);
                    }
                    0b010001 => {
                        // sri: the shifted source fills the low bits and the destination keeps the
                        // top ones, which are as many as the shift.
                        shift_in(self, false);
                        self.f.ls(L_V0);
                        self.getv(rd);
                        self.f.v128c(high_bits_mask(64, right));
                        self.f.simd(simd::V128_AND);
                        self.f.lg(L_V0);
                        self.f.simd(simd::V128_OR);
                        self.setv(rd);
                    }
                    0b010101 => {
                        self.getv(rn);
                        self.f.i32c(left as i32);
                        self.f.simd(simd::I64X2_SHL);
                        if u {
                            // sli: the destination keeps its low bits, and the source's shifted
                            // bits are the top ones.
                            self.f.ls(L_V0);
                            self.getv(rd);
                            self.f.v128c(low_bits_mask(64, left));
                            self.f.simd(simd::V128_AND);
                            self.f.lg(L_V0);
                            self.f.simd(simd::V128_OR);
                        }
                        self.setv(rd);
                    }
                    _ => return self.refuse(format!("unsupported scalar shift op {op:06b} at 0x{addr:x}")),
                }
            }
            Insn::FpDupElement { size, index, rn, rd } => {
                self.f.v128c([0; 16]);
                self.getv(rn);
                let extract = match size {
                    0 => simd::I8X16_EXTRACT_LANE_U,
                    1 => simd::I16X8_EXTRACT_LANE_U,
                    2 => simd::I32X4_EXTRACT_LANE,
                    _ => simd::I64X2_EXTRACT_LANE,
                };
                self.f.simd_lane(extract, index as u8);
                let insert = match size {
                    0 => simd::I8X16_REPLACE_LANE,
                    1 => simd::I16X8_REPLACE_LANE,
                    2 => simd::I32X4_REPLACE_LANE,
                    _ => simd::I64X2_REPLACE_LANE,
                };
                self.f.simd_lane(insert, 0);
                self.setv(rd);
            }
            Insn::VecCopy { q, op, imm5, imm4, rn, rd } => {
                let size = imm5.trailing_zeros();
                let index = imm5 >> (size + 1);
                let lane = 1u32 << size;
                match (op, imm4, size) {
                    // dup from a general register
                    (false, 0b0001, _) => {
                        self.get(rn, size == 3);
                        let splat = match size {
                            0 => simd::I8X16_SPLAT,
                            1 => simd::I16X8_SPLAT,
                            2 => simd::I32X4_SPLAT,
                            _ => simd::I64X2_SPLAT,
                        };
                        self.f.simd(splat);
                        self.setv(rd);
                    }
                    // dup from an element
                    (false, 0b0000, _) => {
                        self.getv(rn);
                        let ext = match size {
                            0 => simd::I8X16_EXTRACT_LANE_U,
                            1 => simd::I16X8_EXTRACT_LANE_U,
                            2 => simd::I32X4_EXTRACT_LANE,
                            _ => simd::I64X2_EXTRACT_LANE,
                        };
                        self.f.simd_lane(ext, index as u8);
                        let splat = match size {
                            0 => simd::I8X16_SPLAT,
                            1 => simd::I16X8_SPLAT,
                            2 => simd::I32X4_SPLAT,
                            _ => simd::I64X2_SPLAT,
                        };
                        self.f.simd(splat);
                        self.setv(rd);
                    }
                    // ins from a general register
                    (false, 0b0011, _) => {
                        self.getv(rd);
                        self.get(rn, size == 3);
                        let insert = match size {
                            0 => simd::I8X16_REPLACE_LANE,
                            1 => simd::I16X8_REPLACE_LANE,
                            2 => simd::I32X4_REPLACE_LANE,
                            _ => simd::I64X2_REPLACE_LANE,
                        };
                        self.f.simd_lane(insert, index as u8);
                        self.setv(rd);
                    }
                    // ins from an element
                    (true, _, _) => {
                        self.getv(rn);
                        let ext = match size {
                            0 => simd::I8X16_EXTRACT_LANE_U,
                            1 => simd::I16X8_EXTRACT_LANE_U,
                            2 => simd::I32X4_EXTRACT_LANE,
                            _ => simd::I64X2_EXTRACT_LANE,
                        };
                        let tmp = if size == 3 { L_T0 } else { L_TI };
                        self.f.simd_lane(ext, (imm4 >> size) as u8);
                        self.f.ls(tmp);
                        self.getv(rd);
                        self.f.lg(tmp);
                        let insert = match size {
                            0 => simd::I8X16_REPLACE_LANE,
                            1 => simd::I16X8_REPLACE_LANE,
                            2 => simd::I32X4_REPLACE_LANE,
                            _ => simd::I64X2_REPLACE_LANE,
                        };
                        self.f.simd_lane(insert, index as u8);
                        self.setv(rd);
                    }
                    // umov/smov: a lane into a general register
                    (false, 0b0111, _) | (false, 0b0101, _) => {
                        let signed = imm4 == 0b0101;
                        self.getv(rn);
                        let ext = match (size, signed) {
                            (0, false) => simd::I8X16_EXTRACT_LANE_U,
                            (0, true) => simd::I8X16_EXTRACT_LANE_S,
                            (1, false) => simd::I16X8_EXTRACT_LANE_U,
                            (1, true) => simd::I16X8_EXTRACT_LANE_S,
                            (2, _) => simd::I32X4_EXTRACT_LANE,
                            _ => simd::I64X2_EXTRACT_LANE,
                        };
                        self.f.simd_lane(ext, index as u8);
                        // The lane arrives as i32 (or i64 for the doubleword form); a W destination
                        // keeps the register's upper half clear, and X destinations extend the way
                        // the operation says (smov sign, umov zero).
                        if size == 3 {
                            // already 64 bits
                        } else if q && signed {
                            self.f.op(I64_EXTEND_I32_S);
                        } else {
                            self.f.op(I64_EXTEND_I32_U);
                        }
                        self.set(rd, true);
                        let _ = lane;
                    }
                    _ => return self.refuse(format!("unsupported copy op at 0x{addr:x}")),
                }
            }
            Insn::VecPermute { q, size, op, rn, rm, rd } => {
                let mask = permute_mask(size, op, if q { 16 } else { 8 })
                    .ok_or_else(|| format!("unsupported permute {op:05b} at 0x{addr:x}"))?;
                self.shuffle(NVEC0 + rn, NVEC0 + rm, mask);
                self.setv(rd);
            }
            Insn::VecExt { q, imm4, rn, rm, rd } => {
                let bytes = if q { 16 } else { 8 };
                let mut mask = [0u8; 16];
                for i in 0..bytes {
                    let src = imm4 + i;
                    // The 64-bit form takes its bytes from the 8-byte operands back to back, so a
                    // source past the first one lives at lane 8 further along.
                    mask[i as usize] = if q || src < 8 { src as u8 } else { (src + 8) as u8 };
                }
                self.shuffle(NVEC0 + rn, NVEC0 + rm, mask);
                self.setv(rd);
            }
            Insn::VecTbl { q, tbx, len, rn, rm, rd } => {
                let _ = q;
                // result = bits from the table where the index is in range, else the destination
                // (tbx) or zero (tbl). One register of the table at a time, because a wasm swizzle
                // only reaches 16 bytes.
                if tbx {
                    self.getv(rd);
                } else {
                    self.f.v128c([0; 16]);
                }
                self.f.ls(L_V0);
                for k in 0..=len {
                    self.getv(rm);
                    self.f.i32c((16 * k) as i32);
                    self.f.simd(simd::I8X16_SPLAT);
                    self.f.simd(simd::I8X16_SUB);
                    self.f.ls(L_V1);
                    self.getv((rn + k) % 32);
                    self.f.lg(L_V1);
                    self.f.simd(simd::I8X16_SWIZZLE);
                    self.f.ls(L_V2);
                    self.f.lg(L_V1);
                    self.f.v128c([16; 16]);
                    self.f.simd(simd::I8X16_LT_U);
                    self.f.ls(L_V3);
                    self.f.lg(L_V2);
                    self.f.lg(L_V0);
                    self.f.lg(L_V3);
                    self.f.simd(simd::V128_BITSELECT);
                    self.f.ls(L_V0);
                }
                self.f.lg(L_V0);
                self.setv(rd);
            }
            Insn::Atomic { is_load, exclusive, size, rn, rt, rs } => {
                let width = 1u32 << size;
                self.addr_base_off(rn, 0);
                if is_load {
                    self.emit_load(L_T1, size, 1, rt);
                } else {
                    self.emit_store(L_T1, size, rt);
                    if exclusive {
                        // The exclusive always succeeds on one thread: the status is zero.
                        self.f.i64c(0);
                        self.f.ls(rs);
                    }
                }
                let _ = width;
            }
            Insn::AtomicCas { size, rn, rt, rs } => {
                // tmp = [rn]; if tmp == Rs then [rn] = Rt; Rs = tmp. One thread, so this is a
                // plain compare followed by a plain store.
                self.addr_base_off(rn, 0);
                self.emit_load(L_T1, size, 1, L_T0);
                self.f.lg(L_T0);
                self.get(rs, true);
                self.f.op(I64_EQ);
                self.open_if();
                self.emit_store(L_T1, size, rt);
                self.close_if();
                self.set_loaded(rs, L_T0);
            }
            Insn::FpToGpr { sf, signed, size, round, fmov, rn, rd } => {
                // `fmov Wd, Sn` reinterprets the bits; the conversions round first and then
                // saturate to the integer range, which is what the truncating conversion does.
                let double = size == 1;
                match (fmov, round) {
                    (true, _) | (_, round::ZERO) => {
                        self.getv(rn);
                        self.f.simd_lane(
                            if double { simd::F64X2_EXTRACT_LANE } else { simd::F32X4_EXTRACT_LANE },
                            0,
                        );
                    }
                    // Ties away from zero is a round of its own, which the scalar sequence builds.
                    (false, round::AWAY) => self.fp_round_away(rn, double),
                    (false, _) => {
                        self.getv(rn);
                        self.f.simd_lane(
                            if double { simd::F64X2_EXTRACT_LANE } else { simd::F32X4_EXTRACT_LANE },
                            0,
                        );
                        self.f.op(match (double, round) {
                            (true, round::UP) => F64_CEIL,
                            (true, round::DOWN) => F64_FLOOR,
                            (true, _) => F64_NEAREST,
                            (false, round::UP) => F32_CEIL,
                            (false, round::DOWN) => F32_FLOOR,
                            (false, _) => F32_NEAREST,
                        });
                    }
                }
                if fmov {
                    self.f.op(if double { I64_REINTERPRET_F64 } else { I32_REINTERPRET_F32 });
                    if !double {
                        self.f.op(I64_EXTEND_I32_U);
                    }
                } else {
                    self.f.sat(if double {
                        if sf {
                            if signed { sat::I64_TRUNC_SAT_F64_S } else { sat::I64_TRUNC_SAT_F64_U }
                        } else if signed {
                            sat::I32_TRUNC_SAT_F64_S
                        } else {
                            sat::I32_TRUNC_SAT_F64_U
                        }
                    } else if sf {
                        if signed { sat::I64_TRUNC_SAT_F32_S } else { sat::I64_TRUNC_SAT_F32_U }
                    } else if signed {
                        sat::I32_TRUNC_SAT_F32_S
                    } else {
                        sat::I32_TRUNC_SAT_F32_U
                    });
                    if !sf {
                        self.f.op(I64_EXTEND_I32_U);
                    }
                }
                self.set(rd, true);
            }
            Insn::FpToGprFixed { sf, unsigned, size, fbits, rn, rd } => {
                let double = size == 1;
                if size > 1 || fbits == 0 || fbits > if double { 64 } else { 32 } {
                    return self.refuse(format!("fixed-point conversion at 0x{addr:x}"));
                }
                self.getv(rn);
                self.f.simd_lane(if double { simd::F64X2_EXTRACT_LANE } else { simd::F32X4_EXTRACT_LANE }, 0);
                // Scaling by a power of two is exact, and an overflow to infinity still saturates
                // to the end of the integer range, which is what the instruction does.
                let scale: u64 = if double {
                    ((1023 + fbits) as u64) << 52
                } else {
                    (((127 + fbits) as u32) << 23) as u64
                };
                self.fp_const(scale, double);
                self.f.op(if double { F64_MUL } else { F32_MUL });
                self.f.sat(if double {
                    if sf {
                        if unsigned { sat::I64_TRUNC_SAT_F64_U } else { sat::I64_TRUNC_SAT_F64_S }
                    } else if unsigned {
                        sat::I32_TRUNC_SAT_F64_U
                    } else {
                        sat::I32_TRUNC_SAT_F64_S
                    }
                } else if sf {
                    if unsigned { sat::I64_TRUNC_SAT_F32_U } else { sat::I64_TRUNC_SAT_F32_S }
                } else if unsigned {
                    sat::I32_TRUNC_SAT_F32_U
                } else {
                    sat::I32_TRUNC_SAT_F32_S
                });
                if !sf {
                    self.f.op(I64_EXTEND_I32_U);
                }
                self.set(rd, true);
            }
            Insn::GprToFp { sf, signed, size, opcode, rn, rd, .. } => {
                let double = size == 1;
                self.f.v128c([0; 16]);
                if opcode == 7 {
                    // fmov: the bits go across unchanged.
                    if sf {
                        self.get(rn, true);
                        self.f.op(F64_REINTERPRET_I64);
                        self.f.simd_lane(simd::F64X2_REPLACE_LANE, 0);
                    } else {
                        self.get(rn, false);
                        self.f.op(F32_REINTERPRET_I32);
                        self.f.simd_lane(simd::F32X4_REPLACE_LANE, 0);
                    }
                } else {
                    // scvtf/ucvtf: an integer converted to FP, rounded in the mode FPCR holds.
                    self.get(rn, sf);
                    self.fp_from_int(sf, signed, double, 0);
                    self.f.simd_lane(if double { simd::F64X2_REPLACE_LANE } else { simd::F32X4_REPLACE_LANE }, 0);
                }
                self.setv(rd);
            }
            Insn::FpTwoSource { size, opcode, rn, rm, rd } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                self.fp_base();
                if (4..=7).contains(&opcode) {
                    self.fp_minmax(rn, rm, double, opcode & 1 == 0, opcode >= 6);
                    self.fp_fixup(double);
                } else {
                    let op = match opcode {
                        0 | 8 => if double { F64_MUL } else { F32_MUL },
                        1 => if double { F64_DIV } else { F32_DIV },
                        2 => if double { F64_ADD } else { F32_ADD },
                        3 => if double { F64_SUB } else { F32_SUB },
                        _ => return self.refuse(format!("floating point opcode {opcode} at 0x{addr:x}")),
                    };
                    // fnmul is the product with the sign flipped, and nothing else differs.
                    let neg = if double { F64_NEG } else { F32_NEG } as u32;
                    let post: [u32; 1] = [neg];
                    self.fp_binary(rn, rm, double, op as u32, if opcode == 8 { &post } else { &[] });
                }
                self.fp_put(rd, double);
            }
            Insn::FpScalarSame { double, multiply, rn, rm, rd } => {
                self.fp_base();
                if multiply {
                    // `fmulx` differs from a plain multiply only for zero times infinity, which it
                    // answers with 2.0 where a multiply gives a NaN.
                    let mul = if double { F64_MUL } else { F32_MUL } as u32;
                    self.fp_binary(rn, rm, double, mul, &[]);
                } else {
                    // `fabd`: the absolute value of the difference.
                    let sub = if double { F64_SUB } else { F32_SUB } as u32;
                    let abs = if double { F64_ABS } else { F32_ABS } as u32;
                    self.fp_binary(rn, rm, double, sub, &[abs]);
                }
                self.fp_put(rd, double);
            }
            Insn::FpFused { size, negate_product, subtract, rn, rm, ra, rd } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                // There is no fused multiply-add in wasm, so this rounds twice and can differ from
                // the instruction in the last bit. docs/poc-results.md records that.
                self.fp_base();
                self.fpcr_flag(FPCR_FZ | FPCR_DN);
                self.f.op(IF);
                self.f.body.push(if double { F64 } else { F32 });
                self.fp_fused(rn, rm, ra, double, negate_product, subtract, true);
                self.f.op(ELSE);
                self.fp_fused(rn, rm, ra, double, negate_product, subtract, false);
                self.f.end();
                self.fp_put(rd, double);
            }
            Insn::FpCompareZero { double, op, integer, rn, rd } => {
                // A comparison against zero that leaves a mask in the lane instead of flags: all
                // ones where it holds, and the rest of the register clear.
                self.getv(rn);
                if integer {
                    self.f.simd_lane(simd::I64X2_EXTRACT_LANE, 0);
                    self.f.i64c(0);
                    self.f.op(match op {
                        0 => I64_EQ,
                        1 => I64_GE_S,
                        2 => I64_GT_S,
                        3 => I64_LE_S,
                        _ => I64_LT_S,
                    });
                } else if double {
                    self.f.simd_lane(simd::F64X2_EXTRACT_LANE, 0);
                    self.f.f64c(0f64.to_bits());
                    self.f.op(match op {
                        0 => F64_EQ,
                        1 => F64_GE,
                        2 => F64_GT,
                        3 => F64_LE,
                        _ => F64_LT,
                    });
                } else {
                    self.f.simd_lane(simd::F32X4_EXTRACT_LANE, 0);
                    self.f.f32c(0f32.to_bits());
                    self.f.op(match op {
                        0 => F32_EQ,
                        1 => F32_GE,
                        2 => F32_GT,
                        3 => F32_LE,
                        _ => F32_LT,
                    });
                }
                let width = if double || integer { 8 } else { 4 };
                let mut yes = [0u8; 16];
                for b in yes.iter_mut().take(width) {
                    *b = 0xff;
                }
                // The typed if is what wasm gives a vector result: `select` on its own is numeric.
                self.f.op(IF);
                self.f.body.push(V128);
                self.f.v128c(yes);
                self.f.op(ELSE);
                self.f.v128c([0u8; 16]);
                self.f.end();
                self.setv(rd);
            }
            Insn::FpCompare { size, zero, rn, rm, .. } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                self.fp_compare_flags(rn, rm, zero, size == 1);
            }
            Insn::FpCondCompare { size, cond, nzcv, rn, rm } => {
                // The flags come from the comparison when the condition holds and from the
                // instruction otherwise, which is how a chain of comparisons short-circuits.
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                self.push_cond(cond);
                self.open_if();
                self.fp_compare_flags(rn, rm, false, size == 1);
                self.f.op(ELSE);
                self.f.i64c(nzcv as i64);
                self.f.ls(32);
                self.close_if();
            }
            Insn::ScalarThree { u, size, op, rn, rm, rd } => {
                // One 64-bit lane, and the rest of the register cleared: a write in a scalar form
                // sets every bit above the value it produces to zero. `add d0, d1, d2` is the
                // 64-bit integer add a program's own number code reaches for.
                if size != 3 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let want = match (u, op) {
                    (false, 0b10000) => I64_ADD,
                    (true, 0b10000) => I64_SUB,
                    _ => {
                        return self.refuse(format!(
                            "unsupported scalar three same u={u} op={op:05b} at 0x{addr:x}"
                        ))
                    }
                };
                self.f.v128c([0; 16]);
                self.getv(rn);
                self.f.simd_lane(simd::I64X2_EXTRACT_LANE, 0);
                self.getv(rm);
                self.f.simd_lane(simd::I64X2_EXTRACT_LANE, 0);
                self.f.op(want);
                self.f.simd_lane(simd::I64X2_REPLACE_LANE, 0);
                self.setv(rd);
            }
            Insn::ScalarTwoMisc { size, negate, rn, rd } => {
                // One lane of the register, as wide as the instruction names, and the rest of the
                // register cleared, as every scalar write does.
                if size < 2 {
                    return self.refuse(format!("scalar two-register width {size} at 0x{addr:x}"));
                }
                let wide = size == 3;
                self.f.v128c([0; 16]);
                if negate {
                    // The zero goes under the lane: both subtracts take the lane off it, and the
                    // other order leaves the lane as it was.
                    if wide {
                        self.f.i64c(0);
                    } else {
                        self.f.i32c(0);
                    }
                    self.getv(rn);
                    self.f.simd_lane(if wide { simd::I64X2_EXTRACT_LANE } else { simd::I32X4_EXTRACT_LANE }, 0);
                    self.f.op(if wide { I64_SUB } else { I32_SUB });
                } else if wide {
                    self.getv(rn);
                    self.f.simd_lane(simd::I64X2_EXTRACT_LANE, 0);
                    // `abs` as `(x ^ (x >> 63)) - (x >> 63)`, which is the value without its sign
                    // bit and wraps the same way the instruction does for the most negative one.
                    self.f.ls(L_T2);
                    self.f.lg(L_T2);
                    self.f.i64c(63);
                    self.f.op(I64_SHR_S);
                    self.f.ls(L_T3);
                    self.f.lg(L_T2);
                    self.f.lg(L_T3);
                    self.f.op(I64_XOR);
                    self.f.lg(L_T3);
                    self.f.op(I64_SUB);
                } else {
                    self.getv(rn);
                    self.f.simd_lane(simd::I32X4_EXTRACT_LANE, 0);
                    self.f.ls(L_TI);
                    self.f.lg(L_TI);
                    self.f.i32c(31);
                    self.f.op(I32_SHR_S);
                    self.f.ls(L_T2);
                    self.f.lg(L_TI);
                    self.f.lg(L_T2);
                    self.f.op(I32_XOR);
                    self.f.lg(L_T2);
                    self.f.op(I32_SUB);
                }
                self.f.simd_lane(if wide { simd::I64X2_REPLACE_LANE } else { simd::I32X4_REPLACE_LANE }, 0);
                self.setv(rd);
            }
            Insn::VecHighToGpr { rn, rd } => {
                self.getv(rn);
                self.f.simd_lane(simd::I64X2_EXTRACT_LANE, 1);
                self.f.ls(rd);
            }
            Insn::GprToVecHigh { rn, rd } => {
                self.getv(rd);
                self.f.lg(rn);
                self.f.simd_lane(simd::I64X2_REPLACE_LANE, 1);
                self.setv(rd);
            }
            Insn::FpCondSelect { size, cond, rn, rm, rd } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                self.push_cond(cond);
                self.f.op(IF);
                self.f.body.push(V128);
                self.fp_base();
                self.fp_get(rn, double);
                self.f.simd_lane(if double { simd::F64X2_REPLACE_LANE } else { simd::F32X4_REPLACE_LANE }, 0);
                self.f.op(ELSE);
                self.fp_base();
                self.fp_get(rm, double);
                self.f.simd_lane(if double { simd::F64X2_REPLACE_LANE } else { simd::F32X4_REPLACE_LANE }, 0);
                self.f.end();
                self.setv(rd);
            }
            Insn::FpOneSource { size, opcode, rn, rd } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                // fcvt changes the width of the register it writes, so it does not share the tail.
                match (opcode, double) {
                    (0b000101, false) => {
                        // Widening is exact, so only FZ and DN reach it: the denormal FZ flushes is
                        // the source's own, which the promotion would have made an ordinary number.
                        self.fp_base();
                        self.fp_arg(rn, false, true);
                        self.f.op(F64_PROMOTE_F32);
                        self.fp_out(rd, true, true);
                        return Ok(());
                    }
                    (0b000100, true) => {
                        self.fp_base();
                        self.fp_arg(rn, true, true);
                        self.f.ls(L_F0);
                        self.fp_narrow();
                        self.fp_out(rd, false, true);
                        return Ok(());
                    }
                    _ => {}
                }
                if opcode == 12 {
                    self.fp_base();
                    self.fp_round_away(rn, double);
                    self.fp_put(rd, double);
                    return Ok(());
                }
                if opcode == 0b001110 || opcode == 0b001111 {
                    // frintx and frinti round to an integral value in the mode FPCR holds.
                    self.fp_base();
                    self.fp_get(rn, double);
                    self.fpcr_round(
                        if double { F64 } else { F32 },
                        if double { L_F0 } else { L_S0 },
                        false,
                        if double {
                            let ops = [F64_NEAREST, F64_CEIL, F64_FLOOR, F64_TRUNC];
                            ops.map(|o| o as u32)
                        } else {
                            let ops = [F32_NEAREST, F32_CEIL, F32_FLOOR, F32_TRUNC];
                            ops.map(|o| o as u32)
                        },
                    );
                    // Rounding a NaN is still a NaN, and DN decides which one.
                    self.fp_fixup(double);
                    self.fp_put(rd, double);
                    return Ok(());
                }
                if opcode == 0b000011 {
                    // fsqrt flushes a denormal operand and a denormal result.
                    self.fp_base();
                    self.fp_arg(rn, double, true);
                    self.f.op(if double { F64_SQRT } else { F32_SQRT });
                    self.fp_out(rd, double, true);
                    return Ok(());
                }
                self.fp_base();
                self.fp_get(rn, double);
                let op = match opcode {
                    0b000000 => None, // fmov: the bits move unchanged
                    0b000001 => Some(if double { F64_ABS } else { F32_ABS }),
                    0b000010 => Some(if double { F64_NEG } else { F32_NEG }),
                    0b001000 => Some(if double { F64_NEAREST } else { F32_NEAREST }),
                    0b001001 => Some(if double { F64_CEIL } else { F32_CEIL }),
                    0b001010 => Some(if double { F64_FLOOR } else { F32_FLOOR }),
                    0b001011 => Some(if double { F64_TRUNC } else { F32_TRUNC }),
                    // The conversions between the float widths are the fp16 ones, and nothing here
                    // advertises fp16.
                    0b000100..=0b000111 => {
                        return self.refuse(format!("half precision floating point at 0x{addr:x}"))
                    }
                    _ => return self.refuse(format!("floating point opcode {opcode} at 0x{addr:x}")),
                };
                if let Some(op) = op {
                    self.f.op(op);
                }
                self.fp_put(rd, double);
            }
            Insn::FpFromInt { double, unsigned, rn, rd } => {
                // The register holds an integer in its low lane, which becomes a float rounded in
                // the mode FPCR holds.
                self.fp_base();
                self.getv(rn);
                self.f.simd_lane(if double { simd::I64X2_EXTRACT_LANE } else { simd::I32X4_EXTRACT_LANE }, 0);
                self.fp_from_int(double, !unsigned, double, 0);
                self.fp_put(rd, double);
            }
            Insn::FpFromIntFixed { sf, unsigned, size, fbits, rn, rd } => {
                // The integer becomes a float rounded in the mode FPCR holds, then scales by a
                // power of two: scaling moves the significand without changing it, so the one
                // rounding the instruction asks for is the one that happens.
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                self.fp_base();
                self.get(rn, sf);
                self.fp_from_int(sf, !unsigned, double, fbits);
                self.fp_put(rd, double);
            }
            Insn::VecFixed { to_float, unsigned, size, lanes, fbits, rn, rd } => {
                let double = size == 1;
                if size > 1 || fbits == 0 || fbits > if double { 64 } else { 32 } {
                    return self.refuse(format!("fixed-point conversion at 0x{addr:x}"));
                }
                // Scaling by a power of two is exact, so the one rounding is the conversion's: to a
                // float it is the integer's own rounding, which `fp_from_int` does in the mode FPCR
                // holds, and to an integer it is the truncation a saturating conversion does.
                let scale: u64 = if double {
                    ((1023 + fbits) as u64) << 52
                } else {
                    (((127 + fbits) as u32) << 23) as u64
                };
                let trunc = if double {
                    if unsigned {
                        sat::I64_TRUNC_SAT_F64_U
                    } else {
                        sat::I64_TRUNC_SAT_F64_S
                    }
                } else if unsigned {
                    sat::I32_TRUNC_SAT_F32_U
                } else {
                    sat::I32_TRUNC_SAT_F32_S
                };
                self.fp_base();
                for lane in 0..lanes {
                    self.getv(rn);
                    if to_float {
                        self.f.simd_lane(
                            if double { simd::I64X2_EXTRACT_LANE } else { simd::I32X4_EXTRACT_LANE },
                            lane as u8,
                        );
                        self.fp_from_int(double, !unsigned, double, fbits);
                        self.f.simd_lane(
                            if double { simd::F64X2_REPLACE_LANE } else { simd::F32X4_REPLACE_LANE },
                            lane as u8,
                        );
                    } else {
                        self.f.simd_lane(
                            if double { simd::F64X2_EXTRACT_LANE } else { simd::F32X4_EXTRACT_LANE },
                            lane as u8,
                        );
                        self.fp_const(scale, double);
                        self.f.op(if double { F64_MUL } else { F32_MUL });
                        self.f.sat(trunc);
                        self.f.simd_lane(
                            if double { simd::I64X2_REPLACE_LANE } else { simd::I32X4_REPLACE_LANE },
                            lane as u8,
                        );
                    }
                }
                self.setv(rd);
            }
            Insn::FpToInt { double, unsigned, rmode, rn, rd } => {
                // The scalar becomes an integer in the same register, saturating at the ends of the
                // range for a value out of it, which is what the instruction does with those and
                // with a NaN. Rounding first is what tells the members of the family apart, and
                // the saturating conversion truncates the rest of the way.
                self.fp_base();
                match rmode {
                    round::AWAY => self.fp_round_away(rn, double),
                    round::ZERO | round::DOWN | round::UP | round::NEAREST => {
                        self.fp_get(rn, double);
                        let pre = match (rmode, double) {
                            (round::DOWN, true) => Some(F64_FLOOR),
                            (round::DOWN, false) => Some(F32_FLOOR),
                            (round::UP, true) => Some(F64_CEIL),
                            (round::UP, false) => Some(F32_CEIL),
                            (round::NEAREST, true) => Some(F64_NEAREST),
                            (round::NEAREST, false) => Some(F32_NEAREST),
                            _ => None,
                        };
                        if let Some(op) = pre {
                            self.f.op(op);
                        }
                    }
                    _ => return self.refuse(format!("floating point rounding {rmode} at 0x{addr:x}")),
                }
                self.f.sat(if double {
                    if unsigned {
                        sat::I64_TRUNC_SAT_F64_U
                    } else {
                        sat::I64_TRUNC_SAT_F64_S
                    }
                } else if unsigned {
                    sat::I32_TRUNC_SAT_F32_U
                } else {
                    sat::I32_TRUNC_SAT_F32_S
                });
                self.f.op(if double { F64_REINTERPRET_I64 } else { F32_REINTERPRET_I32 });
                self.fp_put(rd, double);
            }
            Insn::FpImm { size, imm8, rd } => {
                if size > 1 {
                    return self.refuse(format!("half precision floating point at 0x{addr:x}"));
                }
                let double = size == 1;
                let bits = vfp_expand_imm(imm8, if double { 64 } else { 32 });
                self.fp_base();
                self.fp_const(bits, double);
                self.fp_put(rd, double);
            }
            Insn::B { .. }
            | Insn::Bl { .. }
            | Insn::BCond { .. }
            | Insn::Cbz { .. }
            | Insn::Tbz { .. }
            | Insn::Br { .. }
            | Insn::Blr { .. }
            | Insn::Ret { .. } => unreachable!("terminator reached emit_insn"),
        }
        Ok(())
    }

    fn emit_load_or_store_pair(&mut self, is_load: bool, width: u32, signed_word: bool, addr: u32, r: u32) {
        if is_load {
            if signed_word {
                self.load_access(addr, Access::Load32S64);
                self.set(r, true);
            } else if width == 64 {
                self.emit_load(addr, 3, 1, r);
            } else {
                self.emit_load(addr, 2, 1, r);
            }
        } else if width == 64 {
            self.emit_store(addr, 3, r);
        } else {
            self.emit_store(addr, 2, r);
        }
    }

    fn push_imm(&mut self, imm: u64, sf: bool) {
        if sf {
            self.f.i64c(imm as i64);
        } else {
            self.f.i32c(imm as u32 as i32);
        }
    }
}

fn rf(r: u32) -> bool {
    r != 31
}

// ---------------------------------------------------------------- pages translated at run time

/// One region a page module carries, in the order its dispatch slots were assigned.
pub struct PageRegion {
    pub entry: u64,
    /// The blocks that get a dispatch word, as `(index, address)`: the index is the position in the
    /// region's `br_table`, and the address is the pc the word is keyed on.
    pub slots: Vec<(u32, u64)>,
}

pub struct PageOutput {
    pub wasm: Vec<u8>,
    pub regions: Vec<PageRegion>,
    pub links: Vec<(u64, u64)>,
    /// The bytes of the arena this module's dispatch maps took.
    pub maps: u64,
    /// The bytes of the arena this module's link cells took, from the base the host named.
    pub cells: u64,
    pub unsupported: Vec<(u64, String)>,
}

/// Translate the code around one address into a module that can be added to a running image.
///
/// The module has no memory and no dispatch table of its own: it imports the host's memory and
/// exports its regions, which the host puts in the running image's table and then dispatches to.
pub fn translate_page(
    site: &Site,
    at: u64,
    cfg: &Config,
    cell_base: u64,
    map_top: u64,
    done: &[u64],
) -> Result<PageOutput, String> {
    check_arena(cell_base, map_top)?;
    let page = at & !0xfff;
    let insns = &site.insns;
    let entries = &site.entries;
    let pointer_entries = &site.pointer_entries;
    if !insns.contains_key(&at) {
        return Err(format!("0x{at:x} is not an instruction of this image"));
    }
    // The address that was reached is an entry point by definition: nothing else in the image has
    // to branch to it for it to be executed. It is asked about here rather than written into the
    // site, because the entry set of a program the size of a browser is a hundred thousand
    // addresses and copying it costs more than translating the page does.
    // A pc this page has already been translated for is a place a region already starts, in a
    // module the host has installed: emitting it again would be a second copy of code that is
    // already running, and the host pays for the pages it already has. `done` names those, so a
    // second entry into a page emits what only this entry reaches.
    let is_stop =
        |pc: u64| pc == at || done.contains(&pc) || entries.contains(&pc) || pointer_entries.contains(&pc);

    let mut starts: Vec<u64> = Vec::new();
    starts.push(at);
    for &e in entries.range(page..page + 0x1000).chain(pointer_entries.range(page..page + 0x1000)) {
        if e != at && !done.contains(&e) {
            starts.push(e);
        }
    }

    let inline = Inliner { insns, sole_ref: &site.sole_ref, pointer_entries, pinned: &site.pinned };
    let mut regions: Vec<Region> = Vec::new();
    let mut claimed: BTreeSet<u64> = BTreeSet::new();
    for start in starts {
        if regions.iter().any(|r| r.blocks[0].addr == start) {
            continue;
        }
        let region = discover_region(start, insns, &is_stop, &claimed, &inline, &site.dispatch);
        if region.blocks.is_empty() {
            continue;
        }
        for chunk in split_region(region) {
            claimed.extend(chunk.blocks.iter().map(|b| b.addr));
            regions.push(chunk);
        }
    }
    if regions.len() >= TABLE_SLOTS_MAX as usize {
        return Err(format!("{} regions in one page exceeds the table", regions.len()));
    }

    let mut m = Module::new();
    m.table_import = Some(("env".to_string(), "tbl".to_string()));
    let plan = plan(cfg)?;
    m.mem_imports = (0..plan.chunks)
        .map(|k| ("env".to_string(), if k == 0 { "mem".to_string() } else { format!("g{k}") }))
        .collect();
    let (map_base, map_bytes) = allocate_maps(&mut regions, map_top);
    push_sparse(&mut m, map_base, &map_bytes);
    let Prelude { ids, ty_region } = prelude(&mut m, cfg, &plan, true);
    let layout = Layout {
        bounds_check: cfg.bounds_check,
        trace: cfg.trace,
        trace_from: cfg.trace_from,
        trace_to: cfg.trace_to,
        allow_undefined: cfg.allow_undefined,
        track_slots: cfg.track_slots,
        mem_size: plan.mem_size,
        cell_base,
        map_top,
        chunks: plan.chunks,
        pte_base: plan.pte_base,
    };
    let mut unsupported: Vec<(u64, String)> = Vec::new();
    if std::env::var("KOINEVM_DUMP_REGIONS").is_ok() {
        for (i, r) in regions.iter().enumerate() {
            eprintln!("page region {i} entry 0x{:x}", r.blocks[0].addr);
            for (bi, b) in r.blocks.iter().enumerate() {
                let end = b.insns.last().map(|x| x.0).unwrap_or(b.addr);
                eprintln!("  block {bi}: 0x{:x}..0x{:x} ret {:?} ({} insns)", b.addr, end, b.ret, b.insns.len());
            }
        }
    }
    let (bodies, failed, handed, links, cells_used) =
        emit_regions(&regions, &layout, &ids, ty_region, &mut unsupported, "page");
    let mut out_regions = Vec::new();
    for (i, (region, body)) in regions.iter().zip(bodies).enumerate() {
        let id = m.add_func(ty_region);
        *m.func_mut(id) = body;
        m.exports.push((format!("r{i}"), 0, id));
        // The same rule the image's table is built by: a word for a region's first block, for a block
        // that is an entry point, and for a pc the page's code hands back. The rest are reached by a
        // `br` inside the page, and a `br` to one of them costs a page translation of its own, which
        // is the price the census says is worth paying for the slots it saves.
        let keep = if failed[i] { 1 } else { region.blocks.len() };
        let slots: Vec<(u32, u64)> = region
            .blocks
            .iter()
            .enumerate()
            .take(keep)
            .filter(|(bi, b)| {
                *bi == 0 || (!failed[i] && (handed.contains(&b.addr) || is_stop(b.addr)))
            })
            .map(|(bi, b)| (bi as u32, b.addr))
            .collect();
        out_regions.push(PageRegion { entry: region.blocks[0].addr, slots });
    }
    unsupported.sort();
    Ok(PageOutput {
        wasm: m.encode(),
        regions: out_regions,
        cells: cells_used as u64 * 4,
        links,
        maps: map_bytes.len() as u64,
        unsupported,
    })
}
