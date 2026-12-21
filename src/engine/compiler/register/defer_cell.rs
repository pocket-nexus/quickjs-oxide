//! A captured lexical initialized before anyone can observe its TDZ may
//! allocate its cell at the initializer. A path that skips it allocates none.

use super::analysis::{Analysis, NO_REGION};
use super::{ClosureSource, ClosureVariableKind, Instruction as I, UnlinkedFunction};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Eager,
    Unseen,
    Used,
    Deferred,
}

#[derive(Default)]
pub(super) struct DeferredCells(Vec<State>);

impl DeferredCells {
    pub(super) fn contains(&self, local: u16) -> bool {
        self.0.get(usize::from(local)) == Some(&State::Deferred)
    }

    /// Walk backwards. Every use (including a close and the creation of a
    /// capturing child) must follow the single initializer with no incoming
    /// jump between them. The initializer therefore dominates all uses.
    pub(super) fn plan(
        function: &UnlinkedFunction,
        captured: &[bool],
        analysis: &Analysis,
    ) -> Self {
        if !function.eval_environments().is_empty() || !captured.contains(&true) {
            return Self::default();
        }
        let mut state = Vec::new();
        for (i, (local, &boxed)) in function
            .local_definitions()
            .iter()
            .zip(captured)
            .enumerate()
        {
            if boxed
                && local.is_lexical
                && local.kind == ClosureVariableKind::Normal
                && !local.is_parameter_initializer
                && i >= usize::from(function.metadata().parameter_environment_local_count)
            {
                if state.is_empty() {
                    state.resize(captured.len(), State::Eager);
                }
                state[i] = State::Unseen;
            }
        }
        if state.is_empty() {
            return Self::default();
        }

        // Enqueue each local at most once, so a join costs only the locals
        // first encountered in this backwards stretch of code.
        let mut used = Vec::new();
        // A target at or before the initializer from later code could
        // re-enter it in the same activation.
        let mut lowest_target = usize::MAX;
        for (pc, insn) in function.code().iter().enumerate().rev() {
            if analysis.depth[pc].is_none() {
                continue;
            }
            if let Some(target) = insn.control_effect().target() {
                lowest_target = lowest_target.min(target as usize);
            }
            let mut touch = |local: u16| {
                let slot = &mut state[usize::from(local)];
                match *slot {
                    State::Unseen => {
                        used.push(local);
                        *slot = State::Used;
                    }
                    // A use before initialization needs the original cell.
                    State::Deferred => *slot = State::Eager,
                    _ => {}
                }
            };
            match *insn {
                // A finally subroutine can return to an earlier PC.
                I::Gosub(_) | I::Ret => return Self::default(),
                I::InitializeLocal(local) => {
                    let slot = &mut state[usize::from(local)];
                    // Do not box repeatedly on a back edge, or move a
                    // fallible allocation inside a handler's protected range.
                    *slot = if *slot == State::Used
                        && lowest_target > pc
                        && analysis.regions[pc] == NO_REGION
                    {
                        State::Deferred
                    } else {
                        State::Eager
                    };
                }
                I::SetLocalUninitialized(local) => {
                    // Only resets before the initializer can be omitted.
                    let slot = &mut state[usize::from(local)];
                    if *slot != State::Deferred {
                        *slot = State::Eager;
                    }
                }
                I::GetLocal(local)
                | I::GetLocalCheck(local)
                | I::PutLocal(local)
                | I::PutLocalCheck(local)
                | I::SetLocal(local)
                | I::SetLocalCheck(local)
                | I::InitializeDerivedLocal(local)
                | I::ReturnDerived(local)
                | I::CloseLocal(local) => touch(local),
                I::FClosure(index) => {
                    let Some(child) = function
                        .constants()
                        .get(index as usize)
                        .and_then(|c| c.as_child())
                    else {
                        return Self::default();
                    };
                    for capture in child.closure_variables() {
                        if let ClosureSource::ParentLocal(local) = capture.source {
                            touch(local);
                        }
                    }
                }
                _ => {}
            }
            if analysis.label[pc] {
                for local in used.drain(..) {
                    let slot = &mut state[usize::from(local)];
                    if *slot == State::Used {
                        *slot = State::Eager;
                    }
                }
            }
        }
        Self(state)
    }
}
