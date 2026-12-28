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
use crate::heap::arena::{Arena, Record};
use crate::heap::gc::Room;
use crate::heap::growth::MapGrowth;
use crate::heap::hash::FxHashMap;
use crate::heap::object::ObjectKind;
use crate::heap::{Heap, HeapError};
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

type Program = Option<(RegExpRecord, CompiledRegExp)>;

impl Record for Program {
    fn vacant() -> Self {
        None
    }

    fn extra_bytes(&self) -> usize {
        self.as_ref()
            .map_or(0, |(_, program)| program.owned_bytes())
    }
}

#[derive(Default)]
pub struct RegExpStore {
    programs: Arena<Program>,
    index: FxHashMap<(StringId, StringId), u32>,
    /// Compiled program indices cached per live `(FunctionBytecode, constant)`
    /// literal site so GC does not evict & recompile literals of live functions.
    literal_cache: FxHashMap<(u32, u32), u32>,
    bytecode_literals: FxHashMap<u32, Vec<(u32, u32)>>,
}

impl Heap {
    /// The program's arrays, its arena slot and its key are a single
    /// installation. A collection may release both a slot and a bucket.
    fn insert_program(
        &mut self,
        record: RegExpRecord,
        program: CompiledRegExp,
        keep: &[Value],
    ) -> Result<u32, HeapError> {
        let owned = program.owned_bytes();
        self.charge(owned, keep)?;
        let plan = |heap: &Heap| {
            let table = MapGrowth::for_insert(&heap.regexps.index)?;
            let growth = heap.regexps.programs.growth_for(1, &heap.gc.room);
            if owned.saturating_add(growth).saturating_add(table.bytes) > heap.remaining_bytes() {
                return Err(HeapError::OutOfMemory);
            }
            Ok(table)
        };
        let table = match plan(self) {
            Ok(table) => table,
            Err(_) => {
                self.collect_keeping(keep);
                let table = plan(self)?;
                self.gc.allocated = owned;
                table
            }
        };
        self.gc.allocated = self.gc.allocated.saturating_add(size_of::<Program>());
        table.apply(&mut self.regexps.index);
        let index = self
            .regexps
            .programs
            .alloc(Some((record, program)), &mut self.gc.room);
        self.regexps
            .index
            .insert((record.source, record.flags), index);
        Ok(index)
    }
}

impl RegExpStore {
    #[track_caller]
    fn entry(&self, index: u32) -> &(RegExpRecord, CompiledRegExp) {
        self.programs
            .get(index)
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
        self.programs.is_live(index)
    }

    /// The live programs' records, by index.
    pub(crate) fn records(&self) -> impl Iterator<Item = (u32, RegExpRecord)> + '_ {
        self.programs
            .live_indices()
            .map(|index| (index, self.get(index)))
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
        self.programs.live_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes the live programs hold.
    pub fn bytes(&self) -> usize {
        self.programs.used_bytes()
    }

    pub(crate) fn reserved_bytes(&self) -> usize {
        let lists: usize = self
            .bytecode_literals
            .values()
            .map(|v| v.capacity() * size_of::<(u32, u32)>())
            .sum();
        self.programs.bytes()
            + self.index.allocation_size()
            + self.literal_cache.allocation_size()
            + self.bytecode_literals.allocation_size()
            + lists
    }

    #[inline]
    pub(crate) fn cached_literal(&self, bytecode: u32, constant: u32) -> Option<u32> {
        self.literal_cache.get(&(bytecode, constant)).copied()
    }

    #[inline]
    pub(crate) fn has_bytecode_literals(&self) -> bool {
        !self.bytecode_literals.is_empty()
    }

    #[inline]
    pub(crate) fn bytecode_entries(&self, bytecode: u32) -> Option<&[(u32, u32)]> {
        self.bytecode_literals.get(&bytecode).map(Vec::as_slice)
    }

    pub(crate) fn release_bytecode(&mut self, bytecode: u32) {
        if let Some(entries) = self.bytecode_literals.remove(&bytecode) {
            for (constant, _) in entries {
                self.literal_cache.remove(&(bytecode, constant));
            }
        }
    }

    pub(crate) fn cached_literals(&self) -> impl Iterator<Item = ((u32, u32), u32)> + '_ {
        self.literal_cache.iter().map(|(&k, &v)| (k, v))
    }

    pub(crate) fn clear_marks(&mut self) {
        self.programs.clear_marks();
    }

    #[inline]
    pub(crate) fn mark(&mut self, index: u32) -> Option<RegExpRecord> {
        self.programs.mark(index).then(|| self.get(index))
    }

    pub(crate) fn sweep(&mut self, room: &Room) {
        self.programs.sweep_in(room, |_, slot| {
            let (record, _) = slot.expect("a live program");
            self.index.remove(&(record.source, record.flags));
        });
    }

    pub(crate) fn verify(&self) {
        assert_eq!(
            self.programs.marks_equal_live(),
            None,
            "gc verify: regexp marks"
        );
        assert!(self.programs.free_count_matches());
        assert_eq!(self.index.len(), self.len());
        let listed: usize = self.bytecode_literals.values().map(Vec::len).sum();
        assert_eq!(listed, self.literal_cache.len());
    }
}

impl Heap {
    /// Caches `(bytecode, constant) -> program` when it fits within the heap cap.
    pub(crate) fn cache_regexp_literal(&mut self, bytecode: u32, constant: u32, program: u32) {
        if self
            .regexps
            .literal_cache
            .contains_key(&(bytecode, constant))
        {
            return;
        }
        let Ok(cache_growth) = MapGrowth::for_insert(&self.regexps.literal_cache) else {
            return;
        };
        let list_map_growth = if self.regexps.bytecode_literals.contains_key(&bytecode) {
            None
        } else {
            match MapGrowth::for_insert(&self.regexps.bytecode_literals) {
                Ok(g) => Some(g),
                Err(_) => return,
            }
        };
        let vec_growth = self.regexps.bytecode_literals.get(&bytecode).map_or(
            size_of::<(u32, u32)>() * 4,
            |v| {
                if v.len() == v.capacity() {
                    v.capacity().max(4) * size_of::<(u32, u32)>()
                } else {
                    0
                }
            },
        );
        let total = cache_growth
            .bytes
            .saturating_add(list_map_growth.as_ref().map_or(0, |g| g.bytes))
            .saturating_add(vec_growth);
        if total > self.remaining_bytes() {
            return;
        }
        cache_growth.apply(&mut self.regexps.literal_cache);
        if let Some(g) = list_map_growth {
            g.apply(&mut self.regexps.bytecode_literals);
        }
        self.regexps
            .literal_cache
            .insert((bytecode, constant), program);
        let list = self.regexps.bytecode_literals.entry(bytecode).or_default();
        if list.len() == list.capacity() && list.try_reserve(1).is_err() {
            self.regexps.literal_cache.remove(&(bytecode, constant));
            return;
        }
        list.push((constant, program));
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
    if let Some(program) = cx.heap.regexps.cached_literal(bytecode.0, constant)
        && let Some(shape) = cx.heap.regexp_shapes[0]
    {
        let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
        return cx
            .heap
            .alloc_regexp_with_shape_payload(prototype, shape, program)
            .map(Value::object)
            .map_err(|error| error::heap_error(cx, error));
    }
    let source = cx.heap.bytecode_constant(bytecode, constant);
    let flags = cx.heap.bytecode_constant(bytecode, constant + 1);
    let source = source.as_string().expect("a source atom");
    let flags = flags.as_string().expect("a flags atom");
    let value = regexp_object(cx, source, flags)?;
    let object = value.as_object().expect("a RegExp object");
    let program = cx.heap.header(object).payload;
    cx.heap.cache_regexp_literal(bytecode.0, constant, program);
    Ok(value)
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
            .insert_program(RegExpRecord { source, flags }, program, &keep)
            .map_err(|e| error::heap_error(cx, e))?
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
    if prototype == cx.realm.intrinsic(Intrinsic::RegExpPrototype)
        && let Some(shape) = cx.heap.regexp_shapes[0]
    {
        let keep = [Value::string(source), Value::string(flags)];
        let object = cx
            .heap
            .alloc_regexp_with_shape(prototype, shape, &keep)
            .map_err(|error| error::heap_error(cx, error))?;
        set_program(cx, object, source, flags)?;
        return Ok(Value::object(object));
    }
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
        debug_assert_eq!(slot, 0);
        let shape = cx.heap.shape_of(object);
        cx.realm.regexp_instance_shape.set(Some((shape, slot)));
        cx.heap.regexp_shapes[0] = Some(shape);
    }
    Ok(Value::object(object))
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    fn program_bytes(program: oxide_regexp::CompiledRegExp) -> usize {
        let mut store = super::RegExpStore::default();
        let id = crate::value::StringId(0);
        let record = super::RegExpRecord {
            source: id,
            flags: id,
        };
        store.programs.alloc(
            Some((record, program)),
            &mut crate::heap::gc::Room::unbounded(),
        );
        store.bytes()
    }

    fn assert_owned_payload_bytes(pattern: &str, payload_bytes: usize) {
        let program =
            oxide_regexp::compile(&pattern.encode_utf16().collect::<Vec<_>>(), &[]).unwrap();
        assert!(program.group_names().is_none());
        let inline_bytes = size_of::<Option<(super::RegExpRecord, oxide_regexp::CompiledRegExp)>>()
            + core::mem::size_of_val(program.instructions());
        let expected_exact = size_of::<super::Program>() + program.owned_bytes();
        let actual = program_bytes(program);
        assert_eq!(actual, expected_exact);
        assert!(
            actual >= inline_bytes + payload_bytes,
            "owned instruction payload missing from byte count for {pattern}: {actual} < {}",
            inline_bytes + payload_bytes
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
        let minimum = size_of::<super::Program>()
            + core::mem::size_of_val(program.instructions())
            + pattern.len() * size_of::<u16>();
        assert!(program_bytes(program) >= minimum);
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

    #[test]
    fn literal_cache_survives_gc_while_bytecode_is_live_and_frees_on_collection() {
        use crate::heap::BytecodeTemplate;
        use crate::{Runtime, RuntimeOptions, Value};
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        let source = rt.heap_mut().intern_pinned("alpha|beta").unwrap();
        let flags = rt.heap_mut().intern_pinned("i").unwrap();
        let constants = [Value::string(source), Value::string(flags)];
        let func = rt
            .heap_mut()
            .alloc_bytecode_function(
                None,
                None,
                &[BytecodeTemplate {
                    unit: crate::bytecode::CodeUnitId(0),
                    constants: &constants,
                    children: &[],
                }],
            )
            .unwrap();
        let bc = crate::value::BytecodeId(rt.heap().function_record(func).bytecode);
        let func_root = rt.hold(Value::object(func));

        let re1 = super::new_regexp(&mut rt.cx(), bc, 0).unwrap();
        let program = rt.heap().header(re1.as_object().unwrap()).payload;
        assert_eq!(rt.heap().regexps.cached_literal(bc.0, 0), Some(program));

        // Drop the RegExp object and run GC: the live bytecode must keep the
        // cached program alive without recompiling.
        rt.run_gc();
        assert_eq!(rt.heap().regexps.len(), 1);
        assert_eq!(rt.heap().regexps.cached_literal(bc.0, 0), Some(program));
        assert!(rt.heap().regexps.is_live(program));

        // Evaluating the same literal again hits the cached program and returns
        // distinct RegExp instances sharing that program.
        let re2 = super::new_regexp(&mut rt.cx(), bc, 0).unwrap();
        let re2_root = rt.hold(re2);
        let re3 = super::new_regexp(&mut rt.cx(), bc, 0).unwrap();
        assert_ne!(re3, re2);
        assert_eq!(rt.heap().header(re2.as_object().unwrap()).payload, program);
        assert_eq!(rt.heap().header(re3.as_object().unwrap()).payload, program);
        rt.release(re2_root);

        // Release the function holding the bytecode and run GC: both the cache
        // entry and the compiled program must be collected cleanly.
        rt.release(func_root);
        rt.run_gc();
        assert_eq!(rt.heap().regexps.cached_literal(bc.0, 0), None);
        assert_eq!(rt.heap().regexps.len(), 0);
        assert_eq!(rt.memory_report().code.regexp_bytes, 0);
    }
}
