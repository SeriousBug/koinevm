//! What a region means as a whole, which the emitter asks before it writes one instruction.
//!
//! The decoder hands over a lifted instruction stream one word at a time: it says what an
//! instruction is, never what a run of them does together. Every pass that removes work rather
//! than renames it needs the second answer, so the questions are asked here, once per region, over
//! the blocks the discovery walk already built. Nothing in this module emits wasm.
//!
//! Three facts live here:
//!
//! * which instructions read the condition flags and which write them, and with that the liveness
//!   of the flag register through the region: a write nothing reads again is work not done, and a
//!   comparison that only the branch after it consumes never has to reach the flag register;
//! * the block graph of a region, which the liveness above needs and the address proofs use;
//! * what an access knows about its own page: whether the address is a stack slot inside a frame
//!   the region's own entry guard already proved, which is a check the access does not repeat.

use crate::decode::{Insn, LsMode, PairMode};
use crate::emit::Region;
use std::collections::BTreeSet;

/// Instructions that read the condition flags. `csel` and its family read them, and so does a
/// conditional branch, and the two carry the read forward in different ways: a `csel` is an
/// instruction inside a block, so it makes the flags live from the end of that block backwards,
/// while a branch at the end of the block makes them live on the block's own path only.
pub fn reads_flags(i: &Insn) -> bool {
    matches!(
        i,
        Insn::BCond { .. }
            | Insn::CondSelect { .. }
            | Insn::CondCompare { .. }
            | Insn::AddSubCarry { .. }
            | Insn::FpCondSelect { .. }
            | Insn::FpCondCompare { .. }
    )
}

/// Instructions that write the condition flags. A compare is one of these with no register
/// destination, which is why the fusion below can take its operands and skip the register.
pub fn writes_flags(i: &Insn) -> bool {
    match *i {
        Insn::AddSubImm { setflags, .. }
        | Insn::AddSubReg { setflags, .. }
        | Insn::AddSubExt { setflags, .. }
        | Insn::AddSubCarry { setflags, .. } => setflags,
        Insn::LogicalImm { opc, .. } | Insn::LogicalReg { opc, .. } => opc == 3,
        Insn::CondCompare { .. } | Insn::FpCompare { .. } | Insn::FpCondCompare { .. } => true,
        _ => false,
    }
}

/// What an instruction does to the flags on its way out of the region. A call runs guest code that
/// may write any flag, a return goes back through the dispatcher, and a syscall is a call into the
/// host's ABI: all three leave the condition flags undefined, which is what AAPCS64 says of every
/// public interface and what makes a later read of them illegal anyway. A guest therefore never
/// has to have its flags written to the register file before it crosses one.
pub fn clobbers_flags(i: &Insn) -> bool {
    matches!(i, Insn::Bl { .. } | Insn::Blr { .. } | Insn::Ret { .. } | Insn::Svc)
}

/// One region's flag liveness, indexed by block. `dead[i]` says the flags an instruction of block
/// `i` writes are read again by nothing, so the write does not have to happen.
pub struct Flags {
    pub live_out: Vec<bool>,
    pub dead: Vec<Vec<bool>>,
    /// `live_in[i]`: a path into block `i` reads the flags before anything writes them.
    pub live_in: Vec<bool>,
}

impl Flags {
    pub fn of(region: &Region) -> Flags {
        let n = region.blocks.len();
        // What the block reads *of what it was handed*: a read that comes after the block's own
        // write is answered inside the block and says nothing about what flows in. A conditional
        // branch at the end of a block reads the flags its own predecessor there wrote, which is
        // the whole point of the fusion, and it must not make them live on the way in.
        let mut read = vec![false; n];
        let mut write = vec![false; n];
        for (i, b) in region.blocks.iter().enumerate() {
            let mut written = false;
            for (_, insn) in &b.insns {
                if writes_flags(insn) {
                    write[i] = true;
                    written = true;
                } else if reads_flags(insn) && !written {
                    read[i] = true;
                }
            }
            // A call out of the region leaves the register undefined, so nothing after it may
            // treat the flags it came in with as the ones it leaves with.
            if let Some((_, last)) = b.insns.last() {
                if clobbers_flags(last) {
                    write[i] = true;
                }
            }
        }
        let succs = successors(region);
        // live_in = read before write, or live_out and not written here. A block that writes and
        // then reads counts as a reader, because a reader anywhere before the last writer matters.
        let mut live_in = read.clone();
        let mut live_out = vec![false; n];
        let mut changed = true;
        while changed {
            changed = false;
            for i in 0..n {
                let mut out = false;
                for &(s, leaves) in &succs[i] {
                    out |= match s {
                        Some(s) => live_in[s],
                        // Control continues somewhere this region does not hold. A branch there
                        // has to carry the flags in the register; a call was handled above.
                        None => leaves,
                    };
                }
                if out && !write[i] && !live_in[i] {
                    live_in[i] = true;
                    changed = true;
                }
                if out != live_out[i] {
                    live_out[i] = out;
                    changed = true;
                }
            }
        }
        // What each instruction leaves behind, walking the block backwards from what the block
        // hands on. A write kills the flags it replaces, and a read brings them back to life, so a
        // write whose flags nothing reads before the next writer or the end of the block is dead.
        let mut dead = Vec::with_capacity(n);
        for (i, b) in region.blocks.iter().enumerate() {
            let mut live = live_out[i];
            let mut d = vec![false; b.insns.len()];
            for (k, (_, insn)) in b.insns.iter().enumerate().rev() {
                // A reader that also writes, which a conditional compare is, leaves its own flags
                // behind and reads the ones that were there: walking backwards, its write dies
                // first and its read then brings back what came before it.
                if writes_flags(insn) {
                    d[k] = !live;
                    live = false;
                }
                if reads_flags(insn) {
                    live = true;
                }
            }
            dead.push(d);
        }
        Flags { live_out, dead, live_in }
    }
}

/// Where control leaves a block. `Some(index)` stays inside the region; `None` continues somewhere
/// the region does not hold, and the flag says whether that continuation can read the register.
fn successors(region: &Region) -> Vec<Vec<(Option<usize>, bool)>> {
    let mut out = Vec::with_capacity(region.blocks.len());
    for b in &region.blocks {
        let mut v: Vec<(Option<usize>, bool)> = Vec::new();
        let Some(&(pc, insn)) = b.insns.last() else {
            out.push(v);
            continue;
        };
        let at = |t: u64| region.index_of.get(&t).copied();
        match insn {
            // A call or a return hands the flags to code that may write them: nothing after it
            // reads what this block leaves.
            Insn::Bl { .. } | Insn::Blr { .. } | Insn::Ret { .. } | Insn::Svc => {}
            Insn::B { offset } => v.push((at((pc as i64 + offset) as u64), true)),
            Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } | Insn::Tbz { offset, .. } => {
                v.push((at((pc as i64 + offset) as u64), true));
                v.push((at(pc + 4), true));
            }
            // A computed jump lands wherever the guest's value says, which this region cannot
            // promise is one of its own blocks.
            Insn::Br { .. } => v.push((None, true)),
            _ => v.push((at(pc + 4), true)),
        }
        out.push(v);
    }
    out
}

/// A frame slot the region can reach without checking the page table: `sp + offset`, where the
/// region's entry guard proved the page holding the entry stack pointer is mapped and writable,
/// and nothing in the region can unmap it. A region with a syscall in it can, so no slot is safe
/// there; a call re-enters through the dispatcher, which runs the guard again for the callee.
pub struct StackProof {
    /// The page the entry guard proved, as the offset a stack address has to stay inside.
    pub page: u64,
    /// Whether this region holds a syscall, which is the only thing that can unmap the stack
    /// under a body that is already running.
    pub holds_syscall: bool,
}

impl StackProof {
    pub fn of(region: &Region) -> StackProof {
        let mut holds_syscall = false;
        for b in &region.blocks {
            for (_, insn) in &b.insns {
                holds_syscall |= matches!(insn, Insn::Svc);
            }
        }
        StackProof { page: 1 << 12, holds_syscall }
    }

    /// Whether an access at `sp + offset` is inside the page the entry guard proved. The offset is
    /// measured from the entry stack pointer, which is what the guard loaded: sp only moves by
    /// constants inside a region, and a region whose sp is not a constant in front of the access
    /// does not get the proof at all.
    pub fn covers(&self, offset: i64, width: u64) -> bool {
        if self.holds_syscall {
            return false;
        }
        let Some(end) = offset.checked_add(width as i64) else { return false };
        offset >= -(self.page as i64) / 2 && end <= self.page as i64
    }
}

/// The addresses a region's blocks start at, which is what a dispatch slip names.
pub fn block_starts(region: &Region) -> BTreeSet<u64> {
    region.blocks.iter().map(|b| b.addr).collect()
}

/// A region's stack frame, as far as a page-table check is concerned.
///
/// The region's entry already proves the page holding the stack pointer is mapped and writable.
/// Everything the body then does through `sp` is inside a frame the entry allocated, so the check
/// it repeats per access is asking a question the entry already answered. What makes that sound is
/// that nothing between the entry and the access can change the answer: only a syscall or a call
/// into more guest code can `mprotect` or `munmap` the frame, and a branch that leaves the region
/// lets the dispatcher re-enter it at a block in the middle, where no guard ran.
///
/// So a region earns the proof only when it is sealed: no syscall, no call, no return, no computed
/// jump, nothing that hands control anywhere but its own blocks. A back edge is fine, because the
/// guard ran before it. `deltas[i]` is then `sp` at the end of block `i` relative to the entry, and
/// `None` where two paths into it disagree.
pub struct Frame {
    pub sealed: bool,
    pub deltas: Vec<Option<i64>>,
    /// The window around an entry stack pointer the guard proves: the byte of the page holding it
    /// and the byte of the page below, which together hold everything from one page under the
    /// stack pointer up to it. Where in its own page the stack pointer sits is not known here, so
    /// the window cannot reach above it at all.
    pub below: i64,
    pub above: i64,
    /// The smallest and largest frame a block can be entered with, which is where an access has to
    /// be proved from: the dispatcher can enter any block of a region, and each entry proves the
    /// window around its own stack pointer.
    pub lowest: i64,
    pub highest: i64,
    /// Whether every block the walk reached has one frame, which is what makes the reference the
    /// dispatcher enters with known: a region entered at a block whose frame is unknown proves
    /// nothing, because the window is measured from that entry's stack pointer.
    pub provable: bool,
}

impl Frame {
    pub fn of(region: &Region) -> Frame {
        let n = region.blocks.len();
        // Where the stack pointer is not a constant the proof cannot follow, and accesses in a
        // block whose entry frame is unknown keep their check. That is the whole condition: the
        // guard runs on every entry, including the dispatcher's return to a block in the middle of
        // the region, so a call or a syscall that leaves and comes back is proved again.
        let mut sealed = true;
        for b in &region.blocks {
            for (_, insn) in &b.insns {
                sealed &= !matches!(sp_step(insn), Some(None));
            }
        }
        // `sp` on the way into each block, relative to the entry, where every path in agrees. A
        // block two paths reach with different frames is unknown, and its accesses keep their
        // check; `touched` says whether any path has arrived yet, which is what makes an unknown
        // different from a conflict.
        let mut enter: Vec<Option<i64>> = vec![None; n];
        let mut exit: Vec<Option<i64>> = vec![None; n];
        let mut touched = vec![false; n];
        if n > 0 {
            enter[0] = Some(0);
            touched[0] = true;
        }
        let mut moved = true;
        let mut rounds = 0;
        while moved && rounds < 2 * n + 2 {
            moved = false;
            rounds += 1;
            for i in 0..n {
                let Some(at) = enter[i] else { continue };
                let mut d = at;
                for (_, ins) in &region.blocks[i].insns {
                    if let Some(Some(step)) = sp_step(ins) {
                        d = d.saturating_add(step);
                    }
                }
                if exit[i] != Some(d) {
                    exit[i] = Some(d);
                    moved = true;
                }
                for j in targets(region, i) {
                    if !touched[j] {
                        enter[j] = Some(d);
                        touched[j] = true;
                        moved = true;
                    } else if enter[j] != Some(d) && enter[j].is_some() {
                        enter[j] = None;
                        moved = true;
                    }
                }
            }
        }
        // A block nothing reached is not code this region runs, and an unknown delta there costs
        // nothing: `None` keeps its accesses checked either way.
        for i in 0..n {
            if !touched[i] {
                enter[i] = None;
            }
        }
        // An entry the walk never reached has no frame this can name, and the dispatcher can enter
        // there: nothing in the region is proved then.
        let known: Vec<i64> = (0..n).filter(|&i| touched[i]).filter_map(|i| enter[i]).collect();
        let complete = known.len() == (0..n).filter(|&i| touched[i]).count();
        let lowest = known.iter().copied().min().unwrap_or(0);
        let highest = known.iter().copied().max().unwrap_or(0);
        Frame { sealed, deltas: enter, below: 4096, above: 1, lowest, highest, provable: complete }
    }
}

/// How much an instruction moves `sp`, when it moves it by a constant: `None` is an instruction
/// that does not name it, and `Some(None)` one that does and leaves a value this cannot follow.
pub fn sp_step(i: &Insn) -> Option<Option<i64>> {
    match *i {
        Insn::AddSubImm { rd: 31, sf: true, sub, imm, .. } => {
            Some(Some(if sub { -(imm as i64) } else { imm as i64 }))
        }
        // An addressing writeback is the prologue's own frame allocation.
        Insn::LoadStorePair { rn: 31, mode, offset, .. } => match mode {
            PairMode::Offset => None,
            _ => Some(Some(offset)),
        },
        Insn::LoadStore { rn: 31, mode, offset, .. } => match mode {
            LsMode::Unsigned | LsMode::Unscaled | LsMode::Register => None,
            _ => Some(Some(offset)),
        },
        // Anything else that names sp as a destination leaves a value the proof cannot follow.
        Insn::LogicalImm { rd: 31, .. }
        | Insn::LogicalReg { rd: 31, .. }
        | Insn::Bitfield { rd: 31, .. }
        | Insn::MoveWide { rd: 31, .. }
        | Insn::AddSubReg { rd: 31, .. }
        | Insn::AddSubExt { rd: 31, .. }
        | Insn::AddSubCarry { rd: 31, .. }
        | Insn::CondSelect { rd: 31, .. }
        | Insn::MaddMsub { rd: 31, .. }
        | Insn::Extract { rd: 31, .. }
        | Insn::OneSource { rd: 31, .. }
        | Insn::Div { rd: 31, .. }
        | Insn::MulHigh { rd: 31, .. }
        | Insn::MulLong { rd: 31, .. }
        | Insn::ShiftReg { rd: 31, .. } => Some(None),
        _ => None,
    }
}

/// The blocks inside the region that a block's terminator can reach.
fn targets(region: &Region, i: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let Some(&(pc, ref insn)) = region.blocks[i].insns.last() else { return out };
    let mut add = |t: u64| {
        if let Some(&j) = region.index_of.get(&t) {
            if j != i {
                out.push(j);
            }
        }
    };
    match *insn {
        Insn::B { offset } => add((pc as i64 + offset) as u64),
        Insn::BCond { offset, .. } | Insn::Cbz { offset, .. } | Insn::Tbz { offset, .. } => {
            add((pc as i64 + offset) as u64);
            add(pc + 4);
        }
        Insn::Svc => add(pc + 4),
        _ => add(pc + 4),
    }
    out
}
