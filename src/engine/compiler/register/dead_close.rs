//! Decide when the frame never needs the copy made by `CloseCell`.

use super::{
    Analysis, ClosureSource, ClosureVariableKind, FunctionKind, Instruction, UnlinkedFunction,
};

/// Stack PCs of dead closes, in reverse lowering order. Run this scan only
/// when the lowering encounters its first captured close.
///
/// At a close, the suffix must neither use the local (including through
/// closure creation) nor jump back across the close. This is conservative
/// about joined paths, but takes one pass without a live set per PC. Leave
/// handlers, suspensions and dynamic environments on the ordinary path.
pub(super) fn find(function: &UnlinkedFunction, analysis: &Analysis, first: usize) -> Vec<usize> {
    if !analysis.catches.is_empty()
        || function.metadata().function_kind != FunctionKind::Normal
        || !function.eval_environments().is_empty()
    {
        return Vec::new();
    }

    let locals = function.local_definitions();
    let mut used = vec![false; locals.len()];
    let mut children = vec![false; function.constants().len()];
    let mut closes = Vec::new();
    let mut earliest_target = usize::MAX;
    for pc in (first..function.code().len()).rev() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        use Instruction as I;
        let instruction = &function.code()[pc];
        if let Some(target) = instruction.control_effect().target() {
            earliest_target = earliest_target.min(target as usize);
        }
        match *instruction {
            I::Gosub(_) | I::Ret | I::Eval { .. } | I::ApplyEval { .. } => return Vec::new(),
            I::FClosure(index) => {
                // A child can be instantiated at more than one site. Its
                // last site accounts for every earlier use of its captures.
                let index = index as usize;
                let Some(child) = function.constants().get(index).and_then(|c| c.as_child()) else {
                    return Vec::new();
                };
                if !children[index] {
                    children[index] = true;
                    for capture in child.closure_variables() {
                        if let ClosureSource::ParentLocal(local) = capture.source {
                            used[local as usize] = true;
                        }
                    }
                }
            }
            I::CloseLocal(local) => {
                let index = local as usize;
                // Consider only ordinary lexical bindings. Private names
                // and hidden environments have dedicated implicit accesses.
                if !used[index]
                    && pc < earliest_target
                    && locals[index].is_lexical
                    && locals[index].kind == ClosureVariableKind::Normal
                {
                    closes.push(pc);
                }
                used[index] = true;
            }
            // Even a write needs the frame's fresh cell so that it cannot
            // mutate the binding retained by an earlier closure.
            I::GetLocal(local)
            | I::GetLocalCheck(local)
            | I::PutLocal(local)
            | I::PutLocalCheck(local)
            | I::SetLocal(local)
            | I::SetLocalCheck(local)
            | I::SetLocalUninitialized(local)
            | I::InitializeLocal(local)
            | I::InitializeDerivedLocal(local)
            | I::ReturnDerived(local) => used[local as usize] = true,
            _ => {}
        }
    }
    closes
}
