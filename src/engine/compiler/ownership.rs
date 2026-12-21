//! A sparse view of straight-line stack code. Each tracked value is one
//! fresh definition. Copies share the definition even if lowering later
//! materializes them in different registers. No physical counts here.

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::instruction::{ControlEffect, StackStateEffect};

pub(super) const MAX_CODE: usize = 4096;
const MAX_PLACES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StackPc(pub usize);

/// An allocation and the point at which its last logical place disappears.
/// A missing end includes transfer to the caller and implicit frame teardown.
#[derive(Debug)]
pub(super) struct Lifetime {
    pub start: StackPc,
    pub end: Option<StackPc>,
    /// None when the return transfers the value to the caller. This
    /// differs from the last binding overwrite, which need not read it.
    #[cfg(feature = "local-rc-last-use")]
    pub last_demand: Option<StackPc>,
    places: usize,
}

type Symbol = Option<usize>;

struct Flow {
    values: Vec<Lifetime>,
    locals: Vec<Symbol>,
    stack: Vec<Symbol>,
}

impl Flow {
    fn push_copy(&mut self, symbol: Symbol) {
        if let Some(id) = symbol {
            self.values[id].places += 1;
        }
        self.stack.push(symbol);
    }

    fn kill(&mut self, previous: Symbol, pc: StackPc) {
        if let Some(id) = previous {
            let value = &mut self.values[id];
            value.places -= 1;
            if value.places == 0 {
                value.end = Some(pc);
            }
        }
    }

    /// Transfer on normal completion. A throwing check has no local
    /// successor in the admitted subset. Its operands remain intact.
    fn step(&mut self, pc: StackPc, instruction: &Instruction) -> Option<()> {
        use Instruction::*;
        let stack = instruction.stack_contract();
        let base = self.stack.len().checked_sub(stack.popped)?;
        if stack.state != StackStateEffect::Ordinary
            || base + stack.pushed > MAX_PLACES
            || instruction.potential_effects().may_call_js
        {
            return None;
        }
        // Read operands before updating bindings. This includes a saved
        // expression result whose source binding was overwritten earlier.
        #[cfg(feature = "local-rc-last-use")]
        for &id in self.stack[base..].iter().flatten() {
            self.values[id].last_demand = Some(pc);
        }
        match *instruction {
            Object => {
                self.stack.push(Some(self.values.len()));
                self.values.push(Lifetime {
                    start: pc,
                    end: None,
                    #[cfg(feature = "local-rc-last-use")]
                    last_demand: Some(pc),
                    places: 1,
                });
            }
            // These inputs cannot contain a freshly allocated local. No
            // argument writes, cells or mapped arguments are admitted.
            PushI32(_) | PushFalse | PushTrue | Null | Undefined | GetArg(_) => {
                self.stack.push(None)
            }
            GetLocal(slot) | GetLocalCheck(slot) => {
                let value = *self.locals.get(slot as usize)?;
                #[cfg(feature = "local-rc-last-use")]
                if let Some(id) = value {
                    self.values[id].last_demand = Some(pc);
                }
                self.push_copy(value);
            }
            PutLocal(slot)
            | InitializeLocal(slot)
            | PutLocalCheck(slot)
            | SetLocal(slot)
            | SetLocalCheck(slot) => {
                let incoming = self.stack.pop()?;
                let old = std::mem::replace(self.locals.get_mut(slot as usize)?, incoming);
                self.kill(old, pc);
                if stack.pushed == 1 {
                    self.push_copy(incoming);
                }
            }
            SetLocalUninitialized(slot) => {
                let old = self.locals.get_mut(slot as usize)?.take();
                self.kill(old, pc);
            }
            Dup => self.push_copy(*self.stack.last()?),
            Swap => self.stack.swap(base, base + 1),
            Nip => {
                let top = self.stack.pop()?;
                let old = self.stack.pop()?;
                self.kill(old, pc);
                self.stack.push(top);
            }
            Drop | StrictEq | StrictNeq => {
                // Strict comparison observes identity without retaining it.
                while self.stack.len() > base {
                    let old = self.stack.pop()?;
                    self.kill(old, pc);
                }
                if stack.pushed == 1 {
                    self.stack.push(None);
                }
            }
            Nop | CloseLocal(_) => {}
            // Unknown transfers, heap writes and possible publication.
            _ => return None,
        }
        (self.stack.len() == base + stack.pushed).then_some(())
    }
}

/// The adapter has excluded captured places, spills and special bindings.
/// Never use a partial solution, including on optional allocation failure.
pub(super) fn analyze(
    code: &[Instruction],
    depth: &[Option<u32>],
    locals: usize,
) -> Option<Vec<Lifetime>> {
    if code.len() > MAX_CODE || locals > MAX_PLACES || code.len() != depth.len() {
        return None;
    }
    let sites = code
        .iter()
        .filter(|op| matches!(op, Instruction::Object))
        .count();
    if sites == 0 {
        return None;
    }
    let mut flow = Flow {
        values: Vec::new(),
        locals: Vec::new(),
        stack: Vec::new(),
    };
    flow.values.try_reserve_exact(sites).ok()?;
    flow.locals.try_reserve_exact(locals).ok()?;
    flow.locals.resize(locals, None);
    flow.stack
        .try_reserve_exact(MAX_PLACES.min(code.len() + 1))
        .ok()?;
    for (index, instruction) in code.iter().enumerate() {
        if depth[index] != Some(flow.stack.len() as u32) {
            return None;
        }
        match instruction.control_effect() {
            ControlEffect::Next => flow.step(StackPc(index), instruction)?,
            // Return transfers its input out. Do not drop it or count a
            // frame pop as an opportunity to reclaim anything.
            ControlEffect::Return if matches!(instruction, Instruction::Return) => {
                if let Some(id) = *flow.stack.last()? {
                    debug_assert!(flow.values[id].places > 0);
                    #[cfg(feature = "local-rc-last-use")]
                    {
                        flow.values[id].last_demand = None;
                    }
                }
                return Some(flow.values);
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{MAX_CODE, StackPc, analyze};
    use crate::engine::code::bytecode::Instruction::*;

    #[test]
    fn the_last_use_can_be_an_earlier_operand_after_overwrite() {
        let ops = [Object, SetLocal(0), Null, SetLocal(0), StrictEq, Return];
        let depth = [0, 1, 1, 2, 2, 1].map(Some);
        let plan = analyze(&ops, &depth, 1).unwrap();
        assert_eq!(plan[0].end, Some(StackPc(4)));
        #[cfg(feature = "local-rc-last-use")]
        assert_eq!(plan[0].last_demand, Some(StackPc(4)));
    }

    #[test]
    fn copying_a_value_back_into_its_own_binding_is_neutral() {
        let ops = [
            Object,
            PutLocal(0),
            GetLocal(0),
            PutLocal(0),
            GetLocal(0),
            Return,
        ];
        let depth = [0, 1, 0, 1, 0, 1].map(Some);
        let plan = analyze(&ops, &depth, 1).unwrap();
        assert_eq!(plan[0].end, None);
        #[cfg(feature = "local-rc-last-use")]
        assert_eq!(plan[0].last_demand, None);
    }

    #[test]
    fn bad_depth_and_budget_misses_discard_every_request() {
        assert!(analyze(&[Object, Drop, Undefined, Return], &[Some(0); 4], 1).is_none());
        let mut code = vec![Nop; MAX_CODE + 1];
        code[..2].clone_from_slice(&[Object, Return]);
        let mut depths = vec![None; code.len()];
        depths[..2].copy_from_slice(&[Some(0), Some(1)]);
        assert!(analyze(&code, &depths, 1).is_none());
    }
}
