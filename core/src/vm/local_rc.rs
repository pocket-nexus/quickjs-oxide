//! Precise counting for a single newly allocated empty object. Proof scope
//! is one call of run. No suspended state, frame table or generic write hook.

use super::VmStack;
use crate::bytecode::local_rc::Step;
use crate::{Heap, Insn, ObjectId, Runtime, Value};

/// Policy for compiler-marked straight-line allocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalRcMode {
    /// Execute ordinary register code.
    #[default]
    Off,
    /// Check every count against the active roots. Reclaim only through GC.
    Shadow,
    /// Return a fresh object's storage once its last owner disappears.
    Release,
}

/// Per-runtime saturating diagnostics. A release is a loss of one location.
/// A retirement is the actual return of an allocation to the heap.
#[cfg(feature = "local-rc-stats")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalRcStats {
    pub started: u64,
    pub retains: u64,
    pub releases: u64,
    pub zeros: u64,
    pub retired: u64,
    pub abandoned: u64,
}

impl Runtime {
    /// Select the policy for future allocations. Defaults to off. The
    /// compiler's ordinary register transformations are independent of it.
    pub fn set_local_rc_mode(&mut self, mode: LocalRcMode) {
        self.heap_mut().vm.local_rc = mode;
    }

    #[cfg(feature = "local-rc-stats")]
    pub fn local_rc_stats(&self) -> LocalRcStats {
        self.vm_stack().local_rc_stats
    }
}

fn roots(vm: &VmStack) -> &[Value] {
    &vm.registers[..vm.top as usize]
}

fn verify(vm: &VmStack, target: Value, owners: u16) {
    if cfg!(any(debug_assertions, feature = "gc-stress")) || vm.local_rc == LocalRcMode::Shadow {
        let actual = roots(vm).iter().filter(|&&value| value == target).count();
        assert_eq!(actual, usize::from(owners), "local owner count");
    }
}

#[cfg(feature = "local-rc-stats")]
fn increment(count: &mut u64) {
    *count = count.saturating_add(1);
}

/// Called only by NewObject, immediately after storing its fresh result.
/// The only possible aliases are in registers. Every admitted step keeps
/// that invariant. Return the number of completed instructions so that a
/// miss, including a failed TDZ check, resumes at the original faulting PC.
#[inline(never)]
pub(super) fn run(heap: &mut Heap, base: usize, object: ObjectId, body: &[Insn]) -> usize {
    let vm = &mut heap.vm;
    #[cfg(feature = "local-rc-stats")]
    increment(&mut vm.local_rc_stats.started);
    let target = Value::object(object);
    // One register window has at most 256 owners. A hint covers <= 64
    // steps, each of which can add at most one.
    let mut owners = 1u16;
    verify(vm, target, owners);
    let mut done = 0;
    for &insn in body {
        let Some(step) = Step::decode(insn) else {
            break;
        };
        let regs = &mut vm.registers[base..vm.top as usize];
        let write = match step {
            Step::Nop => None,
            Step::Check(r) => {
                if regs[r as usize].is_empty() {
                    break;
                }
                None
            }
            Step::Swap(a, b) => {
                regs.swap(a as usize, b as usize);
                None
            }
            Step::Primitive { to, value } => Some((to, value)),
            Step::Copy { to, from } => Some((to, regs[from as usize])),
            Step::Compare {
                to,
                left,
                right,
                equal,
            } => {
                let (x, y) = (regs[left as usize], regs[right as usize]);
                // When either operand is this object, strict equality is
                // identity. Leave all other comparisons to normal dispatch.
                if x != target && y != target {
                    break;
                }
                Some((to, Value::bool((x == y) == equal)))
            }
        };
        if let Some((to, value)) = write {
            let old = core::mem::replace(&mut regs[to as usize], value);
            if old != target && value == target {
                owners += 1;
                #[cfg(feature = "local-rc-stats")]
                increment(&mut vm.local_rc_stats.retains);
            } else if old == target && value != target {
                owners -= 1;
                #[cfg(feature = "local-rc-stats")]
                increment(&mut vm.local_rc_stats.releases);
            }
        }
        done += 1;
        verify(vm, target, owners);
        if owners == 0 {
            #[cfg(feature = "local-rc-stats")]
            increment(&mut vm.local_rc_stats.zeros);
            if vm.local_rc != LocalRcMode::Release || roots(vm).contains(&target) {
                return done;
            }
            if !heap.retire_empty_local(object) {
                return done;
            }
            #[cfg(feature = "local-rc-stats")]
            increment(&mut heap.vm.local_rc_stats.retired);
            return done;
        }
    }
    #[cfg(feature = "local-rc-stats")]
    increment(&mut vm.local_rc_stats.abandoned);
    done
}
