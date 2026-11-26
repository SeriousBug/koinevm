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

use crate::decode::Insn;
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
