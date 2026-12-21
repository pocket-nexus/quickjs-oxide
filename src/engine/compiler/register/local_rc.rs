//! Bridge between logical ownership requests and the final register code.

use super::{ConstructorKind, EvalKind, FunctionKind, Lowerer};
use crate::engine::compiler::ownership::{self, Lifetime, StackPc};
use oxide_core::bytecode::local_rc::{self, Step};
use oxide_core::{CodeUnit, Insn, Opcode};

pub(super) fn plan(lowerer: &Lowerer<'_, '_>) -> Option<Vec<Lifetime>> {
    let function = lowerer.function;
    let meta = function.metadata();
    if lowerer.is_script
        || meta.is_module
        || meta.function_kind != FunctionKind::Normal
        || meta.constructor_kind == ConstructorKind::Derived
        || meta.class_initializer_kind.is_some()
        || meta.eval_kind != EvalKind::None
        || meta.function_name_local.is_some()
        || meta.active_function_local.is_some()
        || meta.eval_variable_object_local.is_some()
        || function.parameter_environment().is_some()
        || lowerer.layout.spill.is_some()
        || lowerer.captured_locals.contains(&true)
        || lowerer.captured_arguments.contains(&true)
        || !lowerer.analysis.catches.is_empty()
    {
        return None;
    }
    ownership::analyze(
        lowerer.code,
        &lowerer.analysis.depth,
        meta.local_count as usize,
    )
}

/// The set of actual registers holding this allocation after lowering. A
/// logical copy may be free, and a dropped stack entry can leave a GC root.
struct Owners([bool; 256]);

impl Owners {
    fn new(register: u8) -> Self {
        let mut owners = Self([false; 256]);
        owners.0[register as usize] = true;
        owners
    }

    fn step(&mut self, instruction: Insn) -> Option<()> {
        let slots = &mut self.0;
        match Step::decode(instruction)? {
            Step::Copy { to, from } => slots[to as usize] = slots[from as usize],
            Step::Swap(a, b) => slots.swap(a as usize, b as usize),
            Step::Primitive { to, .. } => slots[to as usize] = false,
            Step::Compare {
                to, left, right, ..
            } => {
                if !slots[left as usize] && !slots[right as usize] {
                    return None;
                }
                slots[to as usize] = false;
            }
            Step::Check(_) | Step::Nop => {}
        }
        Some(())
    }
}

/// The origin identifies the allocation, never the final destination.
/// Stamp only a complete physical lifetime with an actual zero.
fn interval(code: &[Insn], origins: &[usize], end: StackPc) -> Option<usize> {
    let mut owners = Owners::new(code[0].a);
    for (offset, &instruction) in code.iter().enumerate().skip(1).take(local_rc::MAX_STEPS) {
        if origins[offset] > end.0 {
            return None;
        }
        owners.step(instruction)?;
        if !owners.0.contains(&true) {
            return Some(offset);
        }
    }
    None
}

pub(super) fn project(unit: &mut CodeUnit, origins: &[usize], plans: &[Lifetime]) {
    if unit.code.len() != origins.len() || !unit.handlers().is_empty() {
        return;
    }
    let code = &mut *unit.code;
    for pc in 0..code.len() {
        if code[pc].op != Opcode::NewObject || code[pc].imm != 0 {
            continue;
        }
        if let Ok(index) = plans.binary_search_by_key(&origins[pc], |plan| plan.start.0)
            && let Some(end) = plans[index].end
            && let Some(steps) = interval(&code[pc..], &origins[pc..], end)
        {
            local_rc::mark(&mut code[pc], steps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::compiler::{compile_unlinked_script, register::lower_script};
    use oxide_core::{Runtime, RuntimeOptions};

    fn code(source: &str) -> Vec<Insn> {
        let script = compile_unlinked_script(source).unwrap();
        let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
        let root = lower_script(&mut runtime, &script).unwrap().root;
        let child = runtime.code().get(root).children[0];
        runtime.code().get(child).code.to_vec()
    }

    #[test]
    fn only_complete_intervals_in_the_actual_register_program() {
        let program = code("function f(){let a={};let b=a;let t=a===b;b=null;a=null;return t}");
        let start = program
            .iter()
            .position(|i| i.op == Opcode::NewObject)
            .unwrap();
        let span = local_rc::length(program[start]);
        if cfg!(feature = "register-stress") {
            assert_eq!(span, None);
        } else {
            assert_eq!(span, Some(4), "{program:#?}");
            assert_eq!(program[start + 4].op, Opcode::LoadNull);
        }
    }

    #[test]
    fn refuse_publication_or_unmodeled_control() {
        for body in [
            "let a={};return a",
            "let a={};return [a,a={}]",
            "let a={x:1};a=null",
            "let a={}; store(a);a=null",
            "let a={};a.f();a=null",
            "let a={};return ()=>a",
            "let a={};if(x)a=null;else a=1",
            "let a={};try{a=null}finally{x()}",
            "let a={};arguments[0]=a;a=null",
            "let a={};throw a",
        ] {
            let program = code(&format!("function f(x){{{body}}}"));
            assert!(
                program.iter().all(|&i| local_rc::length(i).is_none()),
                "{body}"
            );
        }
    }

    #[test]
    fn never_stamp_a_prefix_that_leaves_a_temporary_alive() {
        let body = [
            Insn::new(Opcode::NewObject, 1, 0, 0, 0),
            Insn::new(Opcode::Mov, 2, 1, 0, 0),
            Insn::new(Opcode::LoadNull, 1, 0, 0, 0),
            Insn::new(Opcode::StrictEq, 2, 2, 1, 0),
        ];
        assert_eq!(interval(&body, &[0, 1, 1, 2], StackPc(1)), None);
        assert_eq!(interval(&body, &[0, 1, 1, 2], StackPc(2)), Some(3));
    }
}
