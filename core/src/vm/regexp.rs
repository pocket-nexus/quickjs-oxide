//! Regular-expression objects: the program store and the `RegExp` object kind.
//! A literal allocates a new object on every evaluation, as the specification
//! requires, over one compiled program per distinct `(source, flags)`, compiled
//! on first use; `new RegExp(source, flags)` shares the store, so a program
//! built in a loop does not grow it without bound. The store lives in the heap:
//! a `RegExp` object's payload names its program, a collection marks the
//! programs of the live objects (and their two atoms), and sweeps the rest.

use alloc::vec::Vec;

use oxide_regexp::CompiledRegExp;

use super::error::{self, ErrorKind};
use super::{Cx, Throw};
use crate::heap::hash::FxHashMap;
use crate::heap::object::ObjectKind;
use crate::runtime::{Intrinsic, Names};
use crate::shape::PropertyFlags;
use crate::value::{BytecodeId, StringId, Value};

/// One distinct `(source, flags)` pair, both atoms, which a live program
/// keeps alive.
#[derive(Clone, Copy, Debug)]
pub struct RegExpRecord {
    pub source: StringId,
    pub flags: StringId,
}

#[derive(Default)]
pub struct RegExpStore {
    /// By program index; `None` for a free slot.
    programs: Vec<Option<(RegExpRecord, CompiledRegExp)>>,
    index: FxHashMap<(StringId, StringId), u32>,
    /// Free slots, reused lowest first.
    free: Vec<u32>,
    /// Under `gc-stress`, slots freed by a sweep are reusable only after the
    /// next one.
    #[cfg(feature = "gc-stress")]
    quarantine: Vec<u32>,
    marks: Vec<u64>,
    live: usize,
    bytes: usize,
}

/// Bytes a program holds, including the arrays its instructions own.
fn program_bytes(program: &CompiledRegExp) -> usize {
    size_of::<Option<(RegExpRecord, CompiledRegExp)>>() + program.owned_bytes()
}

impl RegExpStore {
    /// Install a new program after its bytes have been admitted.
    fn insert(&mut self, source: StringId, flags: StringId, program: CompiledRegExp) -> u32 {
        self.bytes += program_bytes(&program);
        self.live += 1;
        let entry = Some((RegExpRecord { source, flags }, program));
        let index = match self.free.pop() {
            Some(index) => {
                self.programs[index as usize] = entry;
                index
            }
            None => {
                self.programs.push(entry);
                let index = (self.programs.len() - 1) as u32;
                if index as usize / 64 == self.marks.len() {
                    self.marks.push(0);
                }
                index
            }
        };
        self.index.insert((source, flags), index);
        index
    }

    #[track_caller]
    fn entry(&self, index: u32) -> &(RegExpRecord, CompiledRegExp) {
        self.programs[index as usize]
            .as_ref()
            .expect("a live regular-expression program")
    }

    pub fn get(&self, index: u32) -> RegExpRecord {
        self.entry(index).0
    }

    pub fn program(&self, index: u32) -> &CompiledRegExp {
        &self.entry(index).1
    }

    pub(crate) fn is_live(&self, index: u32) -> bool {
        self.programs
            .get(index as usize)
            .is_some_and(|entry| entry.is_some())
    }

    /// The live programs' records, by index.
    pub(crate) fn records(&self) -> impl Iterator<Item = (u32, RegExpRecord)> + '_ {
        self.programs
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| Some((index as u32, entry.as_ref()?.0)))
    }

    /// The lookup table: each `(source, flags)` and the program compiled
    /// from it.
    pub(crate) fn interned(&self) -> impl Iterator<Item = (RegExpRecord, u32)> + '_ {
        self.index
            .iter()
            .map(|(&(source, flags), &index)| (RegExpRecord { source, flags }, index))
    }

    /// Live programs.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Bytes the live programs hold.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn clear_marks(&mut self) {
        self.marks.fill(0);
    }

    /// Marks program `index`; its record if it was not marked yet.
    #[inline]
    pub(crate) fn mark(&mut self, index: u32) -> Option<RegExpRecord> {
        let (word, mask) = ((index / 64) as usize, 1u64 << (index % 64));
        if self.marks[word] & mask != 0 {
            return None;
        }
        self.marks[word] |= mask;
        Some(self.get(index))
    }

    fn is_marked(&self, index: u32) -> bool {
        self.marks[(index / 64) as usize] & (1u64 << (index % 64)) != 0
    }

    /// Frees every unmarked program.
    pub(crate) fn sweep(&mut self) {
        #[cfg(feature = "gc-stress")]
        let held = {
            let released = core::mem::take(&mut self.quarantine);
            self.free.extend_from_slice(&released);
            self.free.len()
        };
        for index in (0..self.programs.len() as u32).rev() {
            if self.is_marked(index) {
                continue;
            }
            let Some((record, program)) = self.programs[index as usize].take() else {
                continue;
            };
            self.index.remove(&(record.source, record.flags));
            self.bytes -= program_bytes(&program);
            self.live -= 1;
            self.free.push(index);
        }
        #[cfg(feature = "gc-stress")]
        self.quarantine.extend(self.free.drain(held..));
    }

    /// Debug check after marking: exactly the live programs are marked.
    pub(crate) fn verify(&self) {
        for (index, program) in self.programs.iter().enumerate() {
            assert_eq!(
                program.is_some(),
                self.is_marked(index as u32),
                "gc verify: regular-expression program {index} is {}",
                if program.is_some() {
                    "live but unreachable"
                } else {
                    "reachable but freed"
                }
            );
        }
    }
}

/// `NewRegExp`: a new `RegExp` object over the program for the literal's
/// `(source, flags)`, constants `constant` and `constant + 1` of the running
/// function, with an own writable `lastIndex` of 0.
#[inline(never)]
pub(crate) fn new_regexp(
    cx: &mut Cx<'_>,
    bytecode: BytecodeId,
    constant: u32,
) -> Result<Value, Throw> {
    let source = cx.heap.bytecode_constant(bytecode, constant);
    let flags = cx.heap.bytecode_constant(bytecode, constant + 1);
    let source = source.as_string().expect("a source atom");
    let flags = flags.as_string().expect("a flags atom");
    regexp_object(cx, source, flags)
}

/// A new `RegExp` object over `(source, flags)` (atoms), compiling them on
/// first use: a `SyntaxError` for an invalid pattern or flags.
pub(crate) fn regexp_object(
    cx: &mut Cx<'_>,
    source: StringId,
    flags: StringId,
) -> Result<Value, Throw> {
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    regexp_object_with(cx, source, flags, prototype)
}

/// Gives `object` the program for `(source, flags)`: a `SyntaxError` when
/// invalid. Keep the old program installed until the replacement fits.
pub(crate) fn set_program(
    cx: &mut Cx<'_>,
    object: crate::value::ObjectId,
    source: StringId,
    flags: StringId,
) -> Result<(), Throw> {
    let index = if let Some(&index) = cx.heap.regexps.index.get(&(source, flags)) {
        index
    } else {
        let units = |id: StringId| -> Vec<u16> {
            cx.heap
                .strings
                .get(id.index())
                .flat()
                .expect("an atom is flat")
                .units()
                .collect()
        };
        let program = oxide_regexp::compile(&units(source), &units(flags)).map_err(|err| {
            error::throw(
                cx,
                ErrorKind::Syntax,
                oxide_regexp::javascript_compile_error_message(&err),
            )
        })?;
        let keep = [
            Value::object(object),
            Value::string(source),
            Value::string(flags),
        ];
        cx.heap
            .charge(program_bytes(&program), &keep)
            .map_err(|e| error::heap_error(cx, e))?;
        cx.heap.regexps.insert(source, flags, program)
    };
    cx.heap.set_payload(object, index);
    Ok(())
}

/// [`regexp_object`] with `prototype` (a subclass's, from `new.target`).
pub(crate) fn regexp_object_with(
    cx: &mut Cx<'_>,
    source: StringId,
    flags: StringId,
    prototype: crate::value::ObjectId,
) -> Result<Value, Throw> {
    let names = cx.realm.names;
    let heap = &mut *cx.heap;
    let mark = heap.roots().mark();
    heap.roots().push(Value::string(source));
    heap.roots().push(Value::string(flags));
    let object = heap.alloc_object(ObjectKind::RegExp, Some(prototype), 1);
    heap.roots().truncate(mark);
    let object = object.map_err(|error| error::heap_error(cx, error))?;
    set_program(cx, object, source, flags)?;
    let heap = &mut *cx.heap;
    heap.add_property(
        object,
        Names::key(names.last_index),
        PropertyFlags::data(true, false, false),
        Value::int32(0),
    )
    .map_err(|error| error::heap_error(cx, error))?;
    if prototype == cx.realm.intrinsic(Intrinsic::RegExpPrototype)
        && cx.realm.regexp_instance_shape.get().is_none()
    {
        let (slot, _) = cx
            .heap
            .lookup_own(object, Names::key(names.last_index))
            .expect("lastIndex");
        cx.realm
            .regexp_instance_shape
            .set(Some((cx.heap.shape_of(object), slot)));
    }
    Ok(Value::object(object))
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    fn assert_owned_payload_bytes(pattern: &str, payload_bytes: usize) {
        let program =
            oxide_regexp::compile(&pattern.encode_utf16().collect::<Vec<_>>(), &[]).unwrap();
        assert!(program.group_names().is_none());
        let inline_bytes = size_of::<Option<(super::RegExpRecord, oxide_regexp::CompiledRegExp)>>()
            + core::mem::size_of_val(program.instructions());
        assert_eq!(
            super::program_bytes(&program),
            inline_bytes + payload_bytes,
            "owned instruction payload missing from byte count for {pattern}"
        );
    }

    #[test]
    fn program_bytes_includes_character_ranges() {
        assert_owned_payload_bytes("[aceg]", 4 * size_of::<oxide_regexp::CharacterRange>());
    }

    #[test]
    fn program_bytes_includes_backreference_captures() {
        assert_owned_payload_bytes("(.)\\1", 1);
    }

    #[test]
    fn program_bytes_includes_backward_backreference_captures() {
        assert_owned_payload_bytes("(.)(?<=\\1)", 1);
    }

    #[test]
    fn program_bytes_includes_repeat_descriptors_and_search_literals() {
        assert_owned_payload_bytes(
            "[aceg]+",
            size_of::<oxide_regexp::ClassRepeat>() + 4 * size_of::<oxide_regexp::CharacterRange>(),
        );
        let pattern: Vec<u16> = "abcdef".encode_utf16().collect();
        let program = oxide_regexp::compile(&pattern, &[]).unwrap();
        assert!(
            super::program_bytes(&program)
                >= size_of::<Option<(super::RegExpRecord, oxide_regexp::CompiledRegExp)>>()
                    + core::mem::size_of_val(program.instructions())
                    + pattern.len() * size_of::<u16>()
        );
    }

    #[test]
    fn failed_recompilation_preserves_the_old_program() {
        use crate::{Intrinsic, Runtime, RuntimeOptions, Throw, Value};
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        let flags = rt.heap_mut().intern_pinned("").unwrap();
        let source = rt.heap_mut().intern_pinned("a").unwrap();
        let next = rt.heap_mut().intern_pinned("(b|c)+").unwrap();
        let re = super::regexp_object(&mut rt.cx(), source, flags).unwrap();
        let root = rt.hold(re);
        let object = re.as_object().unwrap();
        rt.run_gc();
        let old = rt.heap().header(object).payload;
        let before = rt.memory_report();
        rt.heap_mut().gc_mut().limits.max_bytes = before.reserved_bytes();
        let oom = Throw(Value::object(rt.intrinsic(Intrinsic::OutOfMemoryError)));
        assert_eq!(
            super::set_program(&mut rt.cx(), object, next, flags),
            Err(oom)
        );
        assert_eq!(rt.heap().header(object).payload, old);
        assert_eq!(
            rt.memory_report().code.regexp_bytes,
            before.code.regexp_bytes
        );
        assert_eq!(rt.memory_report().code.regexp_programs, 1);
        rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
        super::set_program(&mut rt.cx(), object, next, flags).unwrap();
        assert_ne!(rt.heap().header(object).payload, old);
        rt.release(root);
        rt.run_gc();
        assert_eq!(rt.memory_report().code.regexp_bytes, 0);
    }

    #[test]
    fn unmarked_programs_are_freed_and_their_keys_forgotten() {
        use crate::{Runtime, RuntimeOptions};
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        let source = rt.heap_mut().intern_pinned("a+b").unwrap();
        let other = rt.heap_mut().intern_pinned("c").unwrap();
        let flags = rt.heap_mut().intern_pinned("g").unwrap();
        let re = super::regexp_object(&mut rt.cx(), source, flags).unwrap();
        let root = rt.hold(re);
        let object = re.as_object().unwrap();
        let kept = rt.heap().header(object).payload;
        super::set_program(&mut rt.cx(), object, source, flags).unwrap();
        assert_eq!(rt.heap().header(object).payload, kept);
        super::regexp_object(&mut rt.cx(), other, flags).unwrap();
        assert_eq!(rt.heap().regexps.len(), 2);
        let bytes = rt.heap().regexps.bytes();
        rt.run_gc();
        let store = &rt.heap().regexps;
        assert_eq!(store.len(), 1);
        assert!(store.bytes() < bytes);
        assert_eq!(store.get(kept).source, source);
        // The dropped pair compiles again on its next use.
        let re = super::regexp_object(&mut rt.cx(), other, flags).unwrap();
        let again = rt.heap().header(re.as_object().unwrap()).payload;
        assert_eq!(rt.heap().regexps.get(again).source, other);
        assert_ne!(again, kept);
        assert!(
            super::regexp_object(&mut rt.cx(), flags, source).is_err(),
            "invalid flags"
        );
        rt.release(root);
    }
}
