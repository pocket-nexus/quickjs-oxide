//! `RegExp`: the constructor with `IsRegExp`, `RegExp.escape`,
//! `%RegExp.prototype%`'s `exec` (with `groups` and `indices`), `test`,
//! `toString`, `compile`, the flag accessors and the `Symbol.match`,
//! `matchAll`, `replace`, `search` and `split` protocol, and
//! `%RegExpStringIteratorPrototype%`. Programs run on a string's own one-byte
//! or two-byte storage. `Symbol.species` is dropped: `matchAll` and `split`
//! construct `%RegExp%`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use oxide_regexp::{CompiledRegExp, ExecError, RegExpFlags, ScratchLease};

use super::string::{MAX_STRING, substitution, substring_value};
use super::{
    Native, accessor, install_constructor, link_constructor, methods, plain_object,
    string_latin1_slice, string_units, symbol_method, to_string_id, to_string_tag,
};
use crate::heap::HeapError;
use crate::heap::object::{InternalTag, ObjectKind};
use crate::heap::string::StringRepr;
use crate::runtime::{Intrinsic, Names, WellKnown};
use crate::shape::PropertyFlags;
use crate::value::{ObjectId, StringId, Value};
use crate::vm::error::{self, ErrorKind};
use crate::vm::native::CallSite;
use crate::vm::object as internal;
use crate::vm::{Cx, Throw, iter, ops, property};

/// The flag accessors, in `flags`' order.
const FLAG_GETTERS: [(Native, u8); 8] = [
    (Native::RegExpHasIndices, b'd'),
    (Native::RegExpGlobal, b'g'),
    (Native::RegExpIgnoreCase, b'i'),
    (Native::RegExpMultiline, b'm'),
    (Native::RegExpDotAll, b's'),
    (Native::RegExpUnicode, b'u'),
    (Native::RegExpUnicodeSets, b'v'),
    (Native::RegExpSticky, b'y'),
];

pub(super) fn install(cx: &mut Cx<'_>) -> Result<(), HeapError> {
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    // QuickJS's `js_regexp_funcs` and `js_regexp_proto_funcs`, in order.
    let constructor = install_constructor(cx, Native::RegExpConstructor)?;
    cx.set_intrinsic(Intrinsic::RegExp, constructor);
    methods(cx, constructor, &[Native::RegExpEscape])?;
    let species = WellKnown::key(cx.realm.symbols.species);
    accessor(
        cx,
        constructor,
        species,
        "[Symbol.species]",
        Some(Native::SpeciesGetter),
        None,
    )?;
    super::getter(cx, prototype, "flags", Native::RegExpFlags)?;
    super::getter(cx, prototype, "source", Native::RegExpSource)?;
    // `hasIndices` comes last there, though first in `flags`.
    for &(native, _) in FLAG_GETTERS[1..].iter().chain(&FLAG_GETTERS[..1]) {
        super::getter(cx, prototype, native.js_name(), native)?;
    }
    methods(
        cx,
        prototype,
        &[
            Native::RegExpExec,
            Native::RegExpCompile,
            Native::RegExpTest,
            Native::RegExpToString,
        ],
    )?;
    let symbols = cx.realm.symbols;
    let flags = PropertyFlags::data(true, false, true);
    for (symbol, native) in [
        (symbols.replace, Native::RegExpSymbolReplace),
        (symbols.match_, Native::RegExpSymbolMatch),
        (symbols.match_all, Native::RegExpSymbolMatchAll),
        (symbols.search, Native::RegExpSymbolSearch),
        (symbols.split, Native::RegExpSymbolSplit),
    ] {
        symbol_method(cx, prototype, symbol, native, flags)?;
    }
    link_constructor(cx, constructor, prototype)?;
    let iterator_prototype = cx.realm.intrinsic(Intrinsic::IteratorPrototype);
    let string_iterator = plain_object(cx, Some(iterator_prototype), 2)?;
    cx.set_intrinsic(Intrinsic::RegExpStringIteratorPrototype, string_iterator);
    methods(cx, string_iterator, &[Native::RegExpStringIteratorNext])?;
    to_string_tag(cx, string_iterator, "RegExp String Iterator")
}

fn root(cx: &mut Cx<'_>, value: Value) {
    cx.heap.roots().push(value);
}

pub(crate) fn regexp_object(cx: &Cx<'_>, value: Value) -> Option<ObjectId> {
    value
        .as_object()
        .filter(|&object| cx.heap.object_kind(object) == ObjectKind::RegExp)
}

/// `ToString(value)` as an atom: the program store is keyed by atoms.
fn atom(cx: &mut Cx<'_>, value: Value) -> Result<StringId, Throw> {
    let string = to_string_id(cx, value)?;
    cx.heap
        .intern_string(string)
        .map_err(|error| error::heap_error(cx, error))
}

fn units(cx: &Cx<'_>, string: StringId) -> Vec<u16> {
    cx.heap.string(string).repr().units().collect()
}

fn flags_of(cx: &Cx<'_>, object: ObjectId) -> RegExpFlags {
    cx.heap
        .regexps
        .program(cx.heap.header(object).payload)
        .flags()
}

/// `IsRegExp(value)`.
fn is_regexp(cx: &mut Cx<'_>, value: Value) -> Result<bool, Throw> {
    let Some(object) = value.as_object() else {
        return Ok(false);
    };
    let key = WellKnown::key(cx.realm.symbols.match_);
    let matcher = internal::get_property(cx, object, key)?;
    if !matcher.is_undefined() {
        return Ok(ops::to_boolean(cx.heap, matcher));
    }
    Ok(cx.heap.object_kind(object) == ObjectKind::RegExp)
}

// ---- the constructor ----

/// `RegExp(pattern, flags)` and `new RegExp(…)`.
pub(super) fn constructor(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let (pattern, flags) = (site.arg(cx, 0), site.arg(cx, 1));
    let pattern_is_regexp = is_regexp(cx, pattern)?;
    let new_target = if site.construct {
        site.new_target
    } else {
        let new_target = site.function;
        if pattern_is_regexp && flags.is_undefined() {
            let object = pattern.as_object().unwrap();
            let constructor =
                internal::get_property(cx, object, Names::key(cx.realm.names.constructor))?;
            if constructor == new_target {
                return Ok(pattern);
            }
        }
        new_target
    };
    // `P` and `F`, converted by `RegExpInitialize` after the allocation.
    let (source, flags) = if let Some(object) = regexp_object(cx, pattern) {
        let record = cx.heap.regexps.get(cx.heap.header(object).payload);
        let flags = if flags.is_undefined() {
            Value::string(record.flags)
        } else {
            flags
        };
        let source = Value::string(record.source);
        // The record's atoms die with it: `re.compile()` from a `new.target`
        // proxy's trap below may replace it.
        root(cx, source);
        root(cx, flags);
        (source, flags)
    } else if pattern_is_regexp {
        let object = pattern.as_object().unwrap();
        let names = cx.realm.names;
        let source = internal::get_property(cx, object, Names::key(names.source))?;
        root(cx, source);
        let flags = if flags.is_undefined() {
            internal::get_property(cx, object, Names::key(names.flags))?
        } else {
            flags
        };
        root(cx, flags);
        (source, flags)
    } else {
        (pattern, flags)
    };
    // RegExpAlloc (the prototype), then RegExpInitialize (the pattern,
    // then the flags).
    let prototype =
        internal::prototype_from_constructor(cx, new_target, Intrinsic::RegExpPrototype)?;
    root(cx, Value::object(prototype));
    let source = if source.is_undefined() {
        cx.realm.names.empty
    } else {
        atom(cx, source)?
    };
    root(cx, Value::string(source));
    let flags = if flags.is_undefined() {
        cx.realm.names.empty
    } else {
        atom(cx, flags)?
    };
    crate::vm::regexp::regexp_object_with(cx, source, flags, prototype)
}

/// `RegExp.prototype.compile(pattern, flags)` (Annex B): re-initializes the
/// receiver.
pub(super) fn compile(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let this = site.this(cx);
    let Some(object) = regexp_object(cx, this) else {
        return Err(error::object_expected(cx, "RegExp"));
    };
    let (pattern, flags) = (site.arg(cx, 0), site.arg(cx, 1));
    let (source, flags) = if let Some(other) = regexp_object(cx, pattern) {
        if !flags.is_undefined() {
            return Err(error::type_error(cx, "flags must be undefined"));
        }
        let record = cx.heap.regexps.get(cx.heap.header(other).payload);
        (record.source, record.flags)
    } else {
        let source = if pattern.is_undefined() {
            cx.realm.names.empty
        } else {
            atom(cx, pattern)?
        };
        // Converting the flags may run JavaScript.
        root(cx, Value::string(source));
        let flags = if flags.is_undefined() {
            cx.realm.names.empty
        } else {
            atom(cx, flags)?
        };
        (source, flags)
    };
    crate::vm::regexp::set_program(cx, object, source, flags)?;
    set_last_index(cx, object, Value::int32(0))?;
    Ok(this)
}

/// `RegExp.escape(string)`.
pub(super) fn escape(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let Some(string) = site.arg(cx, 0).as_string() else {
        return Err(error::type_error(cx, "not a string"));
    };
    let text = units(cx, string);
    let mut out = Vec::with_capacity(text.len() * 2);
    let push_text = |out: &mut Vec<u16>, text: String| out.extend(text.encode_utf16());
    // QuickJS's `js_regexp_escape`, by code point.
    for (index, point) in char::decode_utf16(text.iter().copied()).enumerate() {
        let point = point.map_or_else(|error| u32::from(error.unpaired_surrogate()), u32::from);
        let first = index == 0;
        match point {
            9..=13 => {
                out.push(u16::from(b'\\'));
                out.push(u16::from(b"tnvfr"[point as usize - 9]));
            }
            0..=32 => push_text(&mut out, format!("\\x{point:02x}")),
            33..=127 => {
                let byte = point as u8;
                if byte.is_ascii_alphanumeric() {
                    if first {
                        push_text(&mut out, format!("\\x{point:02x}"));
                        continue;
                    }
                } else if b",-=<>#&!%:;@~'`\"".contains(&byte) {
                    push_text(&mut out, format!("\\x{point:02x}"));
                    continue;
                } else if byte != b'_' {
                    out.push(u16::from(b'\\'));
                }
                out.push(point as u16);
            }
            128..=255 => push_text(&mut out, format!("\\x{point:02x}")),
            0xD800..=0xDFFF
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF => push_text(&mut out, format!("\\u{point:04x}")),
            _ => {
                let mut buffer = [0; 2];
                let point = char::from_u32(point).expect("a scalar value");
                out.extend_from_slice(point.encode_utf16(&mut buffer));
            }
        }
    }
    string_units(cx, &out)
}

// ---- accessors ----

/// The receiver's program, `None` for `%RegExp.prototype%` itself; a
/// `TypeError` for anything else that is not a RegExp object.
fn this_record(cx: &mut Cx<'_>, site: &CallSite) -> Result<Option<u32>, Throw> {
    let this = site.this(cx);
    if let Some(object) = this.as_object() {
        if cx.heap.object_kind(object) == ObjectKind::RegExp {
            return Ok(Some(cx.heap.header(object).payload));
        }
        if object == cx.realm.intrinsic(Intrinsic::RegExpPrototype) {
            return Ok(None);
        }
    }
    if this.as_object().is_none() {
        return Err(error::type_error(cx, "not an object"));
    }
    Err(error::object_expected(cx, "RegExp"))
}

/// `EscapeRegExpPattern`: `/` outside a class and line terminators escaped,
/// `(?:)` for the empty pattern.
fn escaped_source(cx: &Cx<'_>, record: Option<u32>) -> Vec<u16> {
    let Some(record) = record.map(|index| cx.heap.regexps.get(index)) else {
        return "(?:)".encode_utf16().collect();
    };
    let source: Vec<u16> = cx.heap.string(record.source).repr().units().collect();
    if source.is_empty() {
        return "(?:)".encode_utf16().collect();
    }
    let mut out = Vec::with_capacity(source.len());
    let (mut class, mut escaped) = (false, false);
    for &unit in &source {
        if escaped {
            escaped = false;
            out.push(unit);
            continue;
        }
        match unit {
            0x5C => escaped = true,
            0x5B => class = true,
            0x5D => class = false,
            0x2F if !class => {
                out.extend([0x5C, 0x2F]);
                continue;
            }
            0x0A => {
                out.extend("\\n".encode_utf16());
                continue;
            }
            0x0D => {
                out.extend("\\r".encode_utf16());
                continue;
            }
            0x2028 => {
                out.extend("\\u2028".encode_utf16());
                continue;
            }
            0x2029 => {
                out.extend("\\u2029".encode_utf16());
                continue;
            }
            _ => {}
        }
        out.push(unit);
    }
    out
}

pub(super) fn source(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let record = this_record(cx, &site)?;
    let text = escaped_source(cx, record);
    string_units(cx, &text)
}

/// `%RegExp.prototype%`'s flag accessors, `exec`, and protocol methods as
/// installed: its non-dictionary shape (rooted in `heap.regexp_shapes[2]`, or
/// `ShapeId(NONE)` if `%RegExp.prototype%` started as a dictionary), each
/// accessor's slot and getter (rooted in `heap.roots.fixed` when non-dictionary
/// so GC can never recycle their `ObjectId`s), and the keys.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegExpFlagCache {
    shape: crate::value::ShapeId,
    slots: [u32; 8],
    getters: [ObjectId; 8],
    keys: [crate::PropertyKey; 8],
    /// `exec`'s slot and the intrinsic `exec`.
    exec_slot: u32,
    exec: ObjectId,
    /// Combined `(slot, expected_object)` table for `exec`, `flags`, and the
    /// 8 individual flag getters for a single tight inline loop without
    /// closure overhead.
    pristine_slots: [(u32, ObjectId); 10],
    /// The slots and intrinsic methods of `@@match`, `@@matchAll`,
    /// `@@replace`, `@@search` and `@@split`.
    symbol_slots: [(crate::SymbolId, u32, ObjectId); 5],
}

/// Well-known RegExp protocol methods indexed directly into `RegExpFlagCache::symbol_slots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum RegExpProtocol {
    Match = 0,
    MatchAll = 1,
    Replace = 2,
    Search = 3,
    Split = 4,
}

impl RegExpProtocol {
    #[inline(always)]
    fn symbol(self, symbols: &crate::runtime::WellKnown) -> crate::SymbolId {
        match self {
            Self::Match => symbols.match_,
            Self::MatchAll => symbols.match_all,
            Self::Replace => symbols.replace,
            Self::Search => symbols.search,
            Self::Split => symbols.split,
        }
    }
}

impl RegExpFlagCache {
    #[inline(always)]
    fn proto_is_pristine(&self, proto_slots: &[Value]) -> bool {
        for &(slot, expected) in &self.pristine_slots {
            if proto_slots[slot as usize] != Value::object(expected) {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn is_proto_pristine(&self, heap: &crate::heap::Heap, prototype: ObjectId) -> bool {
        heap.shape_of(prototype) == self.shape
            && self.proto_is_pristine(heap.slots_slice(prototype))
    }

    #[inline(always)]
    fn proto_exec_is_pristine(&self, proto_slots: &[Value]) -> bool {
        proto_slots[self.exec_slot as usize] == Value::object(self.exec)
    }

    #[inline(always)]
    fn is_proto_exec_pristine(&self, heap: &crate::heap::Heap, prototype: ObjectId) -> bool {
        heap.shape_of(prototype) == self.shape
            && self.proto_exec_is_pristine(heap.slots_slice(prototype))
    }
}

/// Records the flag accessors once every builtin is installed.
pub(super) fn record_flag_cache(cx: &mut Cx<'_>) -> Result<(), HeapError> {
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let mut slots = [0; 8];
    let mut getters = [prototype; 8];
    let mut keys = [crate::PropertyKey::index(0).unwrap(); 8];
    for (index, (native, _)) in FLAG_GETTERS.iter().enumerate() {
        let key = cx.heap.property_key(native.js_name())?;
        let (slot, _) = cx.heap.lookup_own(prototype, key).expect("a flag accessor");
        slots[index] = slot;
        getters[index] = cx
            .heap
            .get_slot(prototype, slot)
            .as_object()
            .expect("a getter");
        keys[index] = key;
    }
    let (flags_slot, _) = cx
        .heap
        .lookup_own(prototype, Names::key(cx.realm.names.flags))
        .expect("RegExp.prototype.flags");
    let flags_getter = cx
        .heap
        .get_slot(prototype, flags_slot)
        .as_object()
        .expect("flags getter");
    let (exec_slot, _) = cx
        .heap
        .lookup_own(prototype, Names::key(cx.realm.names.exec))
        .expect("RegExp.prototype.exec");
    let exec = cx
        .heap
        .get_slot(prototype, exec_slot)
        .as_object()
        .expect("exec");
    let symbols = cx.realm.symbols;
    let mut symbol_slots = [(symbols.match_, 0, prototype); 5];
    for (index, symbol) in [
        symbols.match_,
        symbols.match_all,
        symbols.replace,
        symbols.search,
        symbols.split,
    ]
    .into_iter()
    .enumerate()
    {
        let (slot, _) = cx
            .heap
            .lookup_own(prototype, WellKnown::key(symbol))
            .expect("a RegExp protocol method");
        let method = cx
            .heap
            .get_slot(prototype, slot)
            .as_object()
            .expect("a RegExp protocol method");
        symbol_slots[index] = (symbol, slot, method);
    }
    let mut pristine_slots = [(exec_slot, exec); 10];
    pristine_slots[1] = (flags_slot, flags_getter);
    for index in 0..8 {
        pristine_slots[index + 2] = (slots[index], getters[index]);
    }
    // Dictionary prototypes keep the same ShapeId across mutations and slot
    // reuse, so disable raw-slot shortcuts when `%RegExp.prototype%` starts in
    // dictionary mode (e.g. `--low-memory` / `--lazy-builtins`). Otherwise
    // root the shape and every cached intrinsic function so GC can never
    // recycle their ShapeId or ObjectIds.
    let shape = if cx.heap.is_dictionary(prototype) {
        crate::value::ShapeId(crate::heap::object::NONE)
    } else {
        let shape = cx.heap.shape_of(prototype);
        cx.heap.regexp_shapes[2] = Some(shape);
        for &(_, id) in &pristine_slots {
            cx.heap.add_fixed_root(Value::object(id));
        }
        for &(_, _, id) in &symbol_slots {
            cx.heap.add_fixed_root(Value::object(id));
        }
        shape
    };
    let _ = cx.realm.regexp_flags.set(RegExpFlagCache {
        shape,
        slots,
        getters,
        keys,
        exec_slot,
        exec,
        pristine_slots,
        symbol_slots,
    });
    Ok(())
}

/// The flags of a `%RegExp%` instance whose flag accessors no one changed
/// (the instance has only `lastIndex`, the prototype its intrinsic getters):
/// reading them through the getters would give the program's flags.
fn pristine_flags(cx: &Cx<'_>, object: ObjectId, cache: &RegExpFlagCache) -> Option<RegExpFlags> {
    let heap = &*cx.heap;
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let header = heap.header(object);
    if header.kind != ObjectKind::RegExp
        || Some(header.shape) != cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
        || heap.prototype_of(object) != Some(prototype)
        || heap.shape_of(prototype) != cache.shape
    {
        return None;
    }
    let proto_slots = heap.slots_slice(prototype);
    for index in 0..8 {
        if proto_slots[cache.slots[index] as usize] != Value::object(cache.getters[index]) {
            return None;
        }
    }
    Some(heap.regexps.program(header.payload).flags())
}

/// `get RegExp.prototype.flags`: each flag accessor read in order.
pub(super) fn flags(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let this = site.this(cx);
    let Some(object) = this.as_object() else {
        return Err(error::type_error(cx, "not an object"));
    };
    let cache = cx.realm.regexp_flags.get().expect("the flag cache");
    let mut text = Vec::new();
    if let Some(flags) = pristine_flags(cx, object, cache) {
        for (native, letter) in FLAG_GETTERS {
            let flag = match native {
                Native::RegExpHasIndices => RegExpFlags::HAS_INDICES,
                Native::RegExpGlobal => RegExpFlags::GLOBAL,
                Native::RegExpIgnoreCase => RegExpFlags::IGNORE_CASE,
                Native::RegExpMultiline => RegExpFlags::MULTILINE,
                Native::RegExpDotAll => RegExpFlags::DOT_ALL,
                Native::RegExpUnicode => RegExpFlags::UNICODE,
                Native::RegExpUnicodeSets => RegExpFlags::UNICODE_SETS,
                _ => RegExpFlags::STICKY,
            };
            if flags.contains(flag) {
                text.push(u16::from(letter));
            }
        }
        return string_units(cx, &text);
    }
    for (index, (_, letter)) in FLAG_GETTERS.iter().enumerate() {
        let value = internal::get_property(cx, object, cache.keys[index])?;
        if ops::to_boolean(cx.heap, value) {
            text.push(u16::from(*letter));
        }
    }
    string_units(cx, &text)
}

fn has_flag(cx: &mut Cx<'_>, site: CallSite, flag: RegExpFlags) -> Result<Value, Throw> {
    match this_record(cx, &site)? {
        Some(record) => Ok(Value::bool(
            cx.heap.regexps.program(record).flags().contains(flag),
        )),
        None => Ok(Value::UNDEFINED),
    }
}

macro_rules! flag_getters {
    ($($name:ident => $flag:ident;)*) => {
        $(
            pub(super) fn $name(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
                has_flag(cx, site, RegExpFlags::$flag)
            }
        )*
    };
}

flag_getters! {
    has_indices => HAS_INDICES;
    global => GLOBAL;
    ignore_case => IGNORE_CASE;
    multiline => MULTILINE;
    dot_all => DOT_ALL;
    unicode => UNICODE;
    unicode_sets => UNICODE_SETS;
    sticky => STICKY;
}

/// `RegExp.prototype.toString`: `/source/flags` through the properties.
pub(super) fn to_string(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let this = site.this(cx);
    let Some(object) = this.as_object() else {
        return Err(error::type_error(cx, "not an object"));
    };
    let names = cx.realm.names;
    let source = internal::get_property(cx, object, Names::key(names.source))?;
    let source = to_string_id(cx, source)?;
    // The `flags` getter allocates: `source` stays rooted.
    let mark = cx.heap.roots().mark();
    root(cx, Value::string(source));
    let flags = internal::get_property(cx, object, Names::key(names.flags))
        .and_then(|flags| to_string_id(cx, flags));
    cx.heap.roots().truncate(mark);
    let flags = flags?;
    let mut text = vec![u16::from(b'/')];
    text.extend(cx.heap.string(source).repr().units());
    text.push(u16::from(b'/'));
    text.extend(cx.heap.string(flags).repr().units());
    string_units(cx, &text)
}

// ---- exec ----

/// The slot of `lastIndex` when `object` has a fresh instance's shape
/// (its only property, a writable data property).
#[inline]
fn last_index_slot(cx: &Cx<'_>, object: ObjectId) -> Option<u32> {
    let (shape, slot) = cx.realm.regexp_instance_shape.get()?;
    (cx.heap.shape_of(object) == shape).then_some(slot)
}

#[inline]
fn last_index(cx: &mut Cx<'_>, object: ObjectId) -> Result<u64, Throw> {
    let value = match last_index_slot(cx, object) {
        Some(slot) => cx.heap.get_slot(object, slot),
        None => {
            let names = cx.realm.names;
            property::get_value(cx, object, Names::key(names.last_index))?
        }
    };
    if let Some(index) = value.as_int32()
        && index >= 0
    {
        return Ok(index as u64);
    }
    internal::to_length(cx, value)
}

#[inline]
fn set_last_index(cx: &mut Cx<'_>, object: ObjectId, value: Value) -> Result<(), Throw> {
    if let Some(slot) = last_index_slot(cx, object) {
        cx.heap.set_slot(object, slot, value);
        return Ok(());
    }
    let names = cx.realm.names;
    internal::put(cx, object, Names::key(names.last_index), value, true)
}

fn index_value(index: u64) -> Value {
    crate::vm::number::number(index as f64)
}

const NO_CAPTURE: (u32, u32) = (u32::MAX, u32::MAX);
const INLINE_CAPTURES: usize = 16;

/// Stack-allocated capture spans for up to 16 groups (128 bytes, zero heap
/// allocation on the common path), spilling to `Vec` for > 15 capturing groups.
enum Captures {
    Inline {
        len: usize,
        slots: [(u32, u32); INLINE_CAPTURES],
    },
    Heap(Vec<(u32, u32)>),
}

impl Captures {
    #[inline]
    fn from_lease(lease: &ScratchLease<'_>) -> Self {
        let len = lease.capture_count();
        let (span0, raw) = lease.raw_captures();
        let slot0 = span0.map_or(NO_CAPTURE, |range| (range.start as u32, range.end as u32));
        if len <= INLINE_CAPTURES {
            let mut slots = [NO_CAPTURE; INLINE_CAPTURES];
            if len > 0 {
                slots[0] = slot0;
            }
            for (index, slot) in slots.iter_mut().enumerate().take(len).skip(1) {
                let base = index * 2;
                if let (Some(&Some(start)), Some(&Some(end))) = (raw.get(base), raw.get(base + 1))
                    && start <= end
                {
                    *slot = (start as u32, end as u32);
                }
            }
            Self::Inline { len, slots }
        } else {
            let mut vec = Vec::with_capacity(len);
            if len > 0 {
                vec.push(slot0);
            }
            for index in 1..len {
                let base = index * 2;
                let pair = if let (Some(&Some(start)), Some(&Some(end))) =
                    (raw.get(base), raw.get(base + 1))
                    && start <= end
                {
                    (start as u32, end as u32)
                } else {
                    NO_CAPTURE
                };
                vec.push(pair);
            }
            Self::Heap(vec)
        }
    }

    #[inline]
    fn as_slice(&self) -> &[(u32, u32)] {
        match self {
            Self::Inline { len, slots } => &slots[..*len],
            Self::Heap(vec) => vec,
        }
    }

    #[inline]
    fn get(&self, index: usize) -> Option<(usize, usize)> {
        let &(start, end) = self.as_slice().get(index)?;
        (start != u32::MAX).then_some((start as usize, end as usize))
    }
}

#[cold]
#[inline(never)]
fn exec_error(cx: &mut Cx<'_>, failure: ExecError) -> Throw {
    match failure {
        ExecError::OutOfMemory => error::oom(cx.realm),
        ExecError::Interrupted => {
            cx.heap.vm.interrupted = true;
            cx.heap.vm.poll = 1;
            error::throw(cx, ErrorKind::Internal, "interrupted")
        }
        other => error::throw(cx, ErrorKind::Internal, &other.to_string()),
    }
}

/// Runs a program returning only the full-match span (no capture recording).
fn run_span(
    cx: &mut Cx<'_>,
    program: u32,
    string: StringId,
    start: usize,
) -> Result<Option<(usize, usize)>, Throw> {
    let compiled = cx.heap.regexps.program(program);
    let result = match cx.heap.string(string).repr() {
        StringRepr::OneByte(bytes) => {
            cx.host
                .regexp_scratch
                .find_latin1_atomic(compiled, bytes, start, &cx.host.interrupt)
        }
        StringRepr::TwoByte(units) => {
            let interrupt = &cx.host.interrupt;
            let mut lease = cx.host.regexp_scratch.lease();
            lease.find_utf16(compiled, units, start, || {
                interrupt.load(core::sync::atomic::Ordering::Relaxed)
            })
        }
    };
    result
        .map(|opt| opt.map(|range| (range.start, range.end)))
        .map_err(|failure| exec_error(cx, failure))
}

/// Runs a program on a string's own code units, copying captures without
/// allocating a `RegExpMatch`.
fn run_captures(
    cx: &mut Cx<'_>,
    program: u32,
    string: StringId,
    start: usize,
) -> Result<Option<Captures>, Throw> {
    let compiled = cx.heap.regexps.program(program);
    let interrupt = &cx.host.interrupt;
    let mut lease = cx.host.regexp_scratch.lease();
    let matched = match cx.heap.string(string).repr() {
        StringRepr::OneByte(bytes) => lease.exec_latin1(compiled, bytes, start, || {
            interrupt.load(core::sync::atomic::Ordering::Relaxed)
        }),
        StringRepr::TwoByte(units) => lease.exec_utf16(compiled, units, start, || {
            interrupt.load(core::sync::atomic::Ordering::Relaxed)
        }),
    };
    let out = match matched {
        Ok(true) => Ok(Some(Captures::from_lease(&lease))),
        Ok(false) => Ok(None),
        Err(failure) => Err(failure),
    };
    drop(lease);
    out.map_err(|failure| exec_error(cx, failure))
}

/// `RegExpBuiltinExec` span-only path (for `test`): updates `lastIndex` for
/// global/sticky expressions without recording sub-captures.
fn builtin_match_span(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
) -> Result<Option<(usize, usize)>, Throw> {
    let start = last_index(cx, object)?;
    let flags = flags_of(cx, object);
    let moves = flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
    let start = if moves { start } else { 0 };
    let length = cx.heap.string_len(string) as u64;
    if start > length {
        if moves {
            set_last_index(cx, object, Value::int32(0))?;
        }
        return Ok(None);
    }
    let program = cx.heap.header(object).payload;
    match run_span(cx, program, string, start as usize)? {
        None => {
            if moves {
                set_last_index(cx, object, Value::int32(0))?;
            }
            Ok(None)
        }
        Some(span) => {
            if moves {
                set_last_index(cx, object, index_value(span.1 as u64))?;
            }
            Ok(Some(span))
        }
    }
}

/// `RegExpBuiltinExec` without building the result array: a match from
/// `lastIndex` for a global or sticky expression (which then moves
/// `lastIndex`), from 0 otherwise.
fn builtin_match(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
) -> Result<Option<Captures>, Throw> {
    // `ToLength(lastIndex)` may recompile the expression (`compile`): the
    // flags and the program are read after it.
    let start = last_index(cx, object)?;
    let flags = flags_of(cx, object);
    let moves = flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
    let start = if moves { start } else { 0 };
    let length = cx.heap.string_len(string) as u64;
    if start > length {
        if moves {
            set_last_index(cx, object, Value::int32(0))?;
        }
        return Ok(None);
    }
    let program = cx.heap.header(object).payload;
    match run_captures(cx, program, string, start as usize)? {
        None => {
            if moves {
                set_last_index(cx, object, Value::int32(0))?;
            }
            Ok(None)
        }
        Some(found) => {
            if moves {
                let end = found.get(0).map_or(start as usize, |(_, end)| end);
                set_last_index(cx, object, index_value(end as u64))?;
            }
            Ok(Some(found))
        }
    }
}

#[cold]
#[inline(never)]
fn match_array_slow(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    captures: &[(u32, u32)],
) -> Result<Value, Throw> {
    let start = captures
        .first()
        .filter(|&&(s, _)| s != u32::MAX)
        .map_or(0, |&(s, _)| s as usize);
    let program = cx.heap.header(object).payload;
    let compiled = cx.heap.regexps.program(program);
    let has_groups = compiled.group_names().is_some();
    let has_indices = compiled.flags().contains(RegExpFlags::HAS_INDICES);
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    // General path (also populates `regexp_shapes[1]` on first use).
    let array = cx
        .heap
        .alloc_array(Some(prototype), captures.len() as u32)
        .map_err(|error| error::heap_error(cx, error))?;
    root(cx, Value::object(array));
    let names = cx.realm.names;
    let mut values = if has_groups {
        Vec::with_capacity(captures.len())
    } else {
        Vec::new()
    };
    for &(cap_start, cap_end) in captures {
        let value = if cap_start != u32::MAX {
            substring_value(cx, string, cap_start as usize, cap_end as usize)?
        } else {
            Value::UNDEFINED
        };
        if has_groups {
            root(cx, value);
            values.push(value);
        }
        cx.heap
            .push_element(array, value)
            .map_err(|error| error::heap_error(cx, error))?;
    }
    for (key, value) in [
        (names.index, index_value(start as u64)),
        (names.input, Value::string(string)),
    ] {
        cx.heap
            .add_property(array, Names::key(key), crate::PropertyFlags::DEFAULT, value)
            .map_err(|error| error::heap_error(cx, error))?;
    }
    let group_names: Option<Vec<Option<Vec<u16>>>> = if has_groups {
        cx.heap.regexps.program(program).group_names().map(|names| {
            names
                .iter()
                .map(|name| name.as_ref().map(|name| name.to_vec()))
                .collect()
        })
    } else {
        None
    };
    let groups = match &group_names {
        Some(group_names) => Value::object(groups_object(cx, group_names, &values, |_, value| {
            Ok(value)
        })?),
        None => Value::UNDEFINED,
    };
    root(cx, groups);
    cx.heap
        .add_property(
            array,
            Names::key(names.groups),
            crate::PropertyFlags::DEFAULT,
            groups,
        )
        .map_err(|error| error::heap_error(cx, error))?;
    if cx.heap.regexp_shapes[1].is_none() {
        debug_assert_eq!(
            cx.heap
                .lookup_own(array, Names::key(names.index))
                .map(|(s, _)| s),
            Some(0)
        );
        debug_assert_eq!(
            cx.heap
                .lookup_own(array, Names::key(names.input))
                .map(|(s, _)| s),
            Some(1)
        );
        debug_assert_eq!(
            cx.heap
                .lookup_own(array, Names::key(names.groups))
                .map(|(s, _)| s),
            Some(2)
        );
        cx.heap.regexp_shapes[1] = Some(cx.heap.shape_of(array));
    }
    if has_indices {
        let mut pairs = Vec::with_capacity(captures.len());
        for &(cap_start, cap_end) in captures {
            let pair = if cap_start != u32::MAX {
                Value::object(internal::array_from_list(
                    cx,
                    &[
                        index_value(u64::from(cap_start)),
                        index_value(u64::from(cap_end)),
                    ],
                )?)
            } else {
                Value::UNDEFINED
            };
            root(cx, pair);
            pairs.push(pair);
        }
        let indices = internal::array_from_list(cx, &pairs)?;
        root(cx, Value::object(indices));
        let index_groups = match &group_names {
            Some(group_names) => {
                Value::object(groups_object(cx, group_names, &pairs, |_, value| {
                    Ok(value)
                })?)
            }
            None => Value::UNDEFINED,
        };
        root(cx, index_groups);
        internal::create_data_property_or_throw(
            cx,
            indices,
            Names::key(names.groups),
            index_groups,
        )?;
        internal::create_data_property_or_throw(
            cx,
            array,
            Names::key(names.indices),
            Value::object(indices),
        )?;
    }
    Ok(Value::object(array))
}

/// The match array: the matched text and the captures (`undefined` for one
/// that did not participate), `index`, `input`, `groups`, and `indices` for
/// an expression with the `d` flag.
fn match_array(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    captures: &[(u32, u32)],
) -> Result<Value, Throw> {
    let program = cx.heap.header(object).payload;
    let compiled = cx.heap.regexps.program(program);
    let has_groups = compiled.group_names().is_some();
    let has_indices = compiled.flags().contains(RegExpFlags::HAS_INDICES);
    if !has_groups
        && !has_indices
        && let Some(shape) = cx.heap.regexp_shapes[1]
    {
        let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
        let start = captures
            .first()
            .filter(|&&(s, _)| s != u32::MAX)
            .map_or(0, |&(s, _)| s as usize);
        let slot_values = [
            index_value(start as u64),
            Value::string(string),
            Value::UNDEFINED,
        ];
        let array = cx
            .heap
            .alloc_array_with_shape(Some(prototype), shape, &slot_values, captures.len() as u32)
            .map_err(|error| error::heap_error(cx, error))?;
        root(cx, Value::object(array));
        for (index, &(cap_start, cap_end)) in captures.iter().enumerate() {
            if cap_start != u32::MAX {
                let value = substring_value(cx, string, cap_start as usize, cap_end as usize)?;
                cx.heap
                    .set_dense_element_existing(array, index as u32, value);
            }
        }
        return Ok(Value::object(array));
    }
    match_array_slow(cx, object, string, captures)
}

/// A null-prototype `groups` object: each named group's value (of the
/// participating group when a name is duplicated).
fn groups_object(
    cx: &mut Cx<'_>,
    group_names: &[Option<Vec<u16>>],
    values: &[Value],
    map: impl Fn(&mut Cx<'_>, Value) -> Result<Value, Throw>,
) -> Result<ObjectId, Throw> {
    let groups = cx
        .heap
        .alloc_object(ObjectKind::Ordinary, None, group_names.len() as u32)
        .map_err(|error| error::heap_error(cx, error))?;
    root(cx, Value::object(groups));
    for (index, name) in group_names.iter().enumerate() {
        let Some(name) = name else { continue };
        let value = map(cx, values[index + 1])?;
        let key = cx
            .heap
            .property_key_units(name)
            .map_err(|error| error::heap_error(cx, error))?;
        let existing = internal::ordinary_get_own(cx, groups, key);
        if existing.is_some() && value.is_undefined() {
            continue;
        }
        internal::create_data_property_or_throw(cx, groups, key, value)?;
    }
    Ok(groups)
}

const MAX_RETAINED_CAPTURES_BUF: usize = 256;

#[cold]
#[inline(never)]
fn builtin_exec_utf16(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    program: u32,
    start: usize,
    moves: bool,
) -> Result<Value, Throw> {
    let compiled = cx.heap.regexps.program(program);
    let mut cap_buf = core::mem::take(&mut cx.host.regexp_captures);
    cap_buf.clear();
    let interrupt = &cx.host.interrupt;
    let ok = {
        let StringRepr::TwoByte(units) = cx.heap.string(string).repr() else {
            unreachable!("checked two-byte");
        };
        let mut lease = cx.host.regexp_scratch.lease();
        match lease.exec_utf16(compiled, units, start, || {
            interrupt.load(core::sync::atomic::Ordering::Relaxed)
        }) {
            Ok(true) => {
                let len = lease.capture_count();
                let (span0, raw) = lease.raw_captures();
                cap_buf.reserve(len);
                if len > 0 {
                    cap_buf.push(
                        span0.map_or(NO_CAPTURE, |range| (range.start as u32, range.end as u32)),
                    );
                    for index in 1..len {
                        let base = index * 2;
                        let pair = if let (Some(&Some(s)), Some(&Some(e))) =
                            (raw.get(base), raw.get(base + 1))
                            && s <= e
                        {
                            (s as u32, e as u32)
                        } else {
                            NO_CAPTURE
                        };
                        cap_buf.push(pair);
                    }
                }
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(failure) => Err(failure),
        }
    };
    let result = match ok {
        Err(failure) => Err(exec_error(cx, failure)),
        Ok(false) => {
            if moves {
                set_last_index(cx, object, Value::int32(0))?;
            }
            Ok(Value::NULL)
        }
        Ok(true) => {
            if moves {
                let end = cap_buf
                    .first()
                    .filter(|&&(s, _)| s != u32::MAX)
                    .map_or(start, |&(_, e)| e as usize);
                set_last_index(cx, object, index_value(end as u64))?;
            }
            root(cx, Value::string(string));
            match_array(cx, object, string, &cap_buf)
        }
    };
    if cap_buf.capacity() <= MAX_RETAINED_CAPTURES_BUF {
        cap_buf.clear();
        cx.host.regexp_captures = cap_buf;
    }
    result
}

#[cold]
#[inline(never)]
fn builtin_exec_many_captures_latin1(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    program: u32,
    start: usize,
    moves: bool,
    fast_li_slot: Option<u32>,
) -> Result<Value, Throw> {
    let compiled = cx.heap.regexps.program(program);
    let cap_count = usize::from(compiled.capture_count());
    let mut cap_buf = core::mem::take(&mut cx.host.regexp_captures);
    cap_buf.clear();
    let ok = {
        let StringRepr::OneByte(bytes) = cx.heap.string(string).repr() else {
            unreachable!("checked one-byte");
        };
        let res =
            cx.host
                .regexp_scratch
                .exec_latin1_atomic(compiled, bytes, start, &cx.host.interrupt);
        let out = match res {
            Ok(Some((span0, raw))) => {
                cap_buf.reserve(cap_count);
                if cap_count > 0 {
                    cap_buf.push((span0.start as u32, span0.end as u32));
                    for index in 1..cap_count {
                        let base = index * 2;
                        let pair = if let (Some(&Some(s)), Some(&Some(e))) =
                            (raw.get(base), raw.get(base + 1))
                            && s <= e
                        {
                            (s as u32, e as u32)
                        } else {
                            NO_CAPTURE
                        };
                        cap_buf.push(pair);
                    }
                }
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(failure) => Err(failure),
        };
        cx.host.regexp_scratch.trim_if_oversized();
        out
    };
    let result = match ok {
        Err(failure) => Err(exec_error(cx, failure)),
        Ok(false) => {
            if moves {
                match fast_li_slot {
                    Some(slot) => cx.heap.set_slot(object, slot, Value::int32(0)),
                    None => set_last_index(cx, object, Value::int32(0))?,
                }
            }
            Ok(Value::NULL)
        }
        Ok(true) => {
            if moves {
                let end = cap_buf
                    .first()
                    .filter(|&&(s, _)| s != u32::MAX)
                    .map_or(start, |&(_, e)| e as usize);
                match fast_li_slot {
                    Some(slot) => cx.heap.set_slot(object, slot, index_value(end as u64)),
                    None => set_last_index(cx, object, index_value(end as u64))?,
                }
            }
            root(cx, Value::string(string));
            match_array(cx, object, string, &cap_buf)
        }
    };
    if cap_buf.capacity() <= MAX_RETAINED_CAPTURES_BUF {
        cap_buf.clear();
        cx.host.regexp_captures = cap_buf;
    }
    result
}

/// `RegExpBuiltinExec`.
fn builtin_exec(cx: &mut Cx<'_>, object: ObjectId, string: StringId) -> Result<Value, Throw> {
    // `ToLength(lastIndex)` may recompile the expression (`compile`): the
    // flags and the program are read after it.
    let mut fast_li_slot: Option<u32> = None;
    let start = match last_index_slot(cx, object) {
        Some(slot) => {
            let value = cx.heap.get_slot(object, slot);
            if let Some(index) = value.as_int32()
                && index >= 0
            {
                fast_li_slot = Some(slot);
                index as u64
            } else {
                internal::to_length(cx, value)?
            }
        }
        None => last_index(cx, object)?,
    };
    let program = cx.heap.header(object).payload;
    let compiled = cx.heap.regexps.program(program);
    let flags = compiled.flags();
    let moves = flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
    let start = if moves { start } else { 0 };
    let length = cx.heap.string_len(string) as u64;
    if start > length {
        if moves {
            match fast_li_slot {
                Some(slot) => cx.heap.set_slot(object, slot, Value::int32(0)),
                None => set_last_index(cx, object, Value::int32(0))?,
            }
        }
        return Ok(Value::NULL);
    }
    if !cx.heap.string_is_one_byte(string) {
        return builtin_exec_utf16(cx, object, string, program, start as usize, moves);
    }
    let cap_count = usize::from(compiled.capture_count());
    if cap_count == 1
        && !flags.contains(RegExpFlags::HAS_INDICES)
        && let Some(shape) = cx.heap.regexp_shapes[1]
    {
        let StringRepr::OneByte(bytes) = cx.heap.string(string).repr() else {
            unreachable!("checked one-byte");
        };
        let found = cx.host.regexp_scratch.find_latin1_atomic(
            compiled,
            bytes,
            start as usize,
            &cx.host.interrupt,
        );
        return match found.map_err(|failure| exec_error(cx, failure))? {
            None => {
                if moves {
                    match fast_li_slot {
                        Some(slot) => cx.heap.set_slot(object, slot, Value::int32(0)),
                        None => set_last_index(cx, object, Value::int32(0))?,
                    }
                }
                Ok(Value::NULL)
            }
            Some(range) => {
                if moves {
                    match fast_li_slot {
                        Some(slot) => cx
                            .heap
                            .set_slot(object, slot, index_value(range.end as u64)),
                        None => set_last_index(cx, object, index_value(range.end as u64))?,
                    }
                }
                root(cx, Value::string(string));
                let matched = substring_value(cx, string, range.start, range.end)?;
                let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
                let slot_values = [
                    index_value(range.start as u64),
                    Value::string(string),
                    Value::UNDEFINED,
                ];
                let array = cx
                    .heap
                    .alloc_array_with_shape_elements(
                        Some(prototype),
                        shape,
                        &slot_values,
                        &[matched],
                    )
                    .map_err(|error| error::heap_error(cx, error))?;
                Ok(Value::object(array))
            }
        };
    }
    if cap_count > INLINE_CAPTURES {
        return builtin_exec_many_captures_latin1(
            cx,
            object,
            string,
            program,
            start as usize,
            moves,
            fast_li_slot,
        );
    }
    let mut stack_caps = [NO_CAPTURE; INLINE_CAPTURES];
    let matched = {
        let StringRepr::OneByte(bytes) = cx.heap.string(string).repr() else {
            unreachable!("checked one-byte");
        };
        let res = cx.host.regexp_scratch.exec_latin1_atomic(
            compiled,
            bytes,
            start as usize,
            &cx.host.interrupt,
        );
        let out = match res {
            Ok(Some((span0, raw))) => {
                if cap_count > 0 {
                    stack_caps[0] = (span0.start as u32, span0.end as u32);
                    for (index, slot) in stack_caps.iter_mut().enumerate().take(cap_count).skip(1) {
                        let base = index * 2;
                        if let (Some(&Some(s)), Some(&Some(e))) = (raw.get(base), raw.get(base + 1))
                            && s <= e
                        {
                            *slot = (s as u32, e as u32);
                        }
                    }
                }
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(failure) => Err(failure),
        };
        cx.host.regexp_scratch.trim_if_oversized();
        out
    };
    match matched.map_err(|failure| exec_error(cx, failure))? {
        false => {
            if moves {
                match fast_li_slot {
                    Some(slot) => cx.heap.set_slot(object, slot, Value::int32(0)),
                    None => set_last_index(cx, object, Value::int32(0))?,
                }
            }
            Ok(Value::NULL)
        }
        true => {
            if moves {
                let end = if stack_caps[0].0 != u32::MAX {
                    stack_caps[0].1 as usize
                } else {
                    start as usize
                };
                match fast_li_slot {
                    Some(slot) => cx.heap.set_slot(object, slot, index_value(end as u64)),
                    None => set_last_index(cx, object, index_value(end as u64))?,
                }
            }
            match_array(cx, object, string, &stack_caps[..cap_count])
        }
    }
}

/// Whether `object`'s `exec` is the intrinsic one.
fn intrinsic_exec(cx: &mut Cx<'_>, object: ObjectId) -> Result<bool, Throw> {
    if let Some(cache) = cx.realm.regexp_flags.get() {
        let heap = &*cx.heap;
        let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
        let header = heap.header(object);
        if header.kind == ObjectKind::RegExp
            && Some(header.shape) == cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
            && heap.prototype_of(object) == Some(prototype)
            && heap.shape_of(prototype) == cache.shape
        {
            return Ok(heap.get_slot(prototype, cache.exec_slot) == Value::object(cache.exec));
        }
    }
    let key = Names::key(cx.realm.names.exec);
    let exec = match property::lookup(cx.heap, &cx.realm.names, object, key) {
        property::Lookup::Hit(property::Found::Data(exec)) => exec,
        _ => return Ok(false),
    };
    let intrinsic = exec.as_object().is_some_and(|exec| {
        cx.heap.object_kind(exec) == ObjectKind::Function
            && cx.heap.function_record(exec).native == Native::RegExpExec.index()
    });
    Ok(intrinsic)
}

/// `RegExpExec(R, S)`.
fn regexp_exec(cx: &mut Cx<'_>, object: ObjectId, string: StringId) -> Result<Value, Throw> {
    if cx.heap.object_kind(object) == ObjectKind::RegExp && intrinsic_exec(cx, object)? {
        return builtin_exec(cx, object, string);
    }
    let exec = internal::get_property(cx, object, Names::key(cx.realm.names.exec))?;
    if ops::is_callable(cx.heap, exec) {
        let result = crate::vm::call(cx, exec, Value::object(object), &[Value::string(string)])?;
        if result.as_object().is_none() && !result.is_null() {
            return Err(error::type_error(
                cx,
                "RegExp exec method must return an object or null",
            ));
        }
        return Ok(result);
    }
    if cx.heap.object_kind(object) != ObjectKind::RegExp {
        return Err(error::object_expected(cx, "RegExp"));
    }
    builtin_exec(cx, object, string)
}

pub(super) fn exec(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let this = site.this(cx);
    let Some(object) = regexp_object(cx, this) else {
        return Err(error::object_expected(cx, "RegExp"));
    };
    let arg0 = site.arg(cx, 0);
    let string = match arg0.as_string() {
        Some(string) => string,
        None => to_string_id(cx, arg0)?,
    };
    builtin_exec(cx, object, string)
}

pub(super) fn test(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    // 22.2.6.16: an object receiver, the input by ToString, then
    // RegExpExec (its `exec`, or the built-in matcher).
    let this = site.this(cx);
    if this.as_object().is_none() {
        return Err(error::type_error(cx, "not an object"));
    }
    let input = site.arg(cx, 0);
    let string = to_string_id(cx, input)?;
    root(cx, Value::string(string));
    if let Some(object) = regexp_object(cx, this)
        && intrinsic_exec(cx, object)?
    {
        return Ok(Value::bool(
            builtin_match_span(cx, object, string)?.is_some(),
        ));
    }
    let exec = property::get(cx, this, Names::key(cx.realm.names.exec))?;
    if ops::is_callable(cx.heap, exec) {
        root(cx, exec);
        let result = crate::vm::call(cx, exec, this, &[Value::string(string)])?;
        if result.as_object().is_none() && !result.is_null() {
            return Err(error::type_error(
                cx,
                "RegExp exec method must return an object or null",
            ));
        }
        return Ok(Value::bool(!result.is_null()));
    }
    let Some(object) = regexp_object(cx, this) else {
        return Err(error::object_expected(cx, "RegExp"));
    };
    Ok(Value::bool(
        builtin_match_span(cx, object, string)?.is_some(),
    ))
}

// ---- the Symbol protocol ----

fn this_object(cx: &mut Cx<'_>, site: &CallSite) -> Result<ObjectId, Throw> {
    match site.this(cx).as_object() {
        Some(object) => Ok(object),
        None => Err(error::type_error(cx, "not an object")),
    }
}

/// `ToString(Get(rx, "flags"))` as code units.
fn flags_text(cx: &mut Cx<'_>, object: ObjectId) -> Result<Vec<u16>, Throw> {
    let flags = internal::get_property(cx, object, Names::key(cx.realm.names.flags))?;
    let flags = to_string_id(cx, flags)?;
    Ok(units(cx, flags))
}

fn has(flags: &[u16], flag: u8) -> bool {
    flags.contains(&u16::from(flag))
}

/// `AdvanceStringIndex`: one unit, or a surrogate pair in Unicode mode.
fn advance(cx: &Cx<'_>, string: StringId, index: u64, unicode: bool) -> u64 {
    let repr = &cx.heap.string(string).repr();
    if !unicode || index + 1 >= repr.len() as u64 {
        return index + 1;
    }
    let lead = repr.unit(index as usize);
    let trail = repr.unit(index as usize + 1);
    if (0xD800..0xDC00).contains(&lead) && (0xDC00..0xE000).contains(&trail) {
        index + 2
    } else {
        index + 1
    }
}

/// After an empty match: `lastIndex` advances past it.
fn advance_empty(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    unicode: bool,
) -> Result<(), Throw> {
    let index = last_index(cx, object)?;
    let next = advance(cx, string, index, unicode);
    set_last_index(cx, object, index_value(next))
}

/// `ToString(Get(result, "0"))`.
fn matched_text(cx: &mut Cx<'_>, result: Value) -> Result<StringId, Throw> {
    let result = result.as_object().expect("a match result");
    let key = crate::PropertyKey::index(0).expect("an index key");
    let matched = internal::get_property(cx, result, key)?;
    to_string_id(cx, matched)
}

#[inline]
fn advance_utf16(units: &[u16], index: usize, unicode: bool) -> usize {
    if !unicode || index + 1 >= units.len() {
        return index + 1;
    }
    let lead = units[index];
    let trail = units[index + 1];
    if (0xD800..0xDC00).contains(&lead) && (0xDC00..0xE000).contains(&trail) {
        index + 2
    } else {
        index + 1
    }
}

fn symbol_match_pristine(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    flags: RegExpFlags,
) -> Result<Value, Throw> {
    if !flags.contains(RegExpFlags::GLOBAL) {
        return builtin_exec(cx, object, string);
    }
    let unicode = flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
    set_last_index(cx, object, Value::int32(0))?;
    let program = cx.heap.header(object).payload;
    let compiled = cx.heap.regexps.program(program);
    let interrupt = &cx.host.interrupt;
    let mut lease = cx.host.regexp_scratch.lease();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let res: Result<(), ExecError> = (|| {
        match cx.heap.string(string).repr() {
            StringRepr::OneByte(bytes) => {
                let len = bytes.len();
                let mut pos = 0usize;
                let mut iters = 0usize;
                while let Some(range) = lease.find_latin1_fast(compiled, bytes, pos, || {
                    interrupt.load(core::sync::atomic::Ordering::Relaxed)
                })? {
                    spans.push((range.start, range.end));
                    iters = iters.wrapping_add(1);
                    if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                        return Err(ExecError::Interrupted);
                    }
                    pos = if range.is_empty() {
                        range.end + 1
                    } else {
                        range.end
                    };
                    if pos > len {
                        break;
                    }
                }
            }
            StringRepr::TwoByte(units) => {
                let len = units.len();
                let mut pos = 0usize;
                let mut iters = 0usize;
                while let Some(range) = lease.find_utf16(compiled, units, pos, || {
                    interrupt.load(core::sync::atomic::Ordering::Relaxed)
                })? {
                    spans.push((range.start, range.end));
                    iters = iters.wrapping_add(1);
                    if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                        return Err(ExecError::Interrupted);
                    }
                    pos = if range.is_empty() {
                        advance_utf16(units, range.end, unicode)
                    } else {
                        range.end
                    };
                    if pos > len {
                        break;
                    }
                }
            }
        }
        Ok(())
    })();
    drop(lease);
    if let Err(failure) = res {
        return Err(exec_error(cx, failure));
    }
    if spans.is_empty() {
        return Ok(Value::NULL);
    }
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    let array = cx
        .heap
        .alloc_array(Some(prototype), spans.len() as u32)
        .map_err(|error| error::heap_error(cx, error))?;
    root(cx, Value::object(array));
    for (start, end) in spans {
        let matched = substring_value(cx, string, start, end)?;
        cx.heap
            .push_element(array, matched)
            .map_err(|error| error::heap_error(cx, error))?;
    }
    Ok(Value::object(array))
}

/// `RegExp.prototype[Symbol.match](string)`.
pub(super) fn symbol_match(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_object(cx, &site)?;
    let string = site.arg(cx, 0);
    let string = to_string_id(cx, string)?;
    if let Some(flags) = pristine_exec_flags(cx, object) {
        return symbol_match_pristine(cx, object, string, flags);
    }
    let flags = flags_text(cx, object)?;
    if !has(&flags, b'g') {
        return regexp_exec(cx, object, string);
    }
    let unicode = has(&flags, b'u') || has(&flags, b'v');
    set_last_index(cx, object, Value::int32(0))?;
    let array = internal::array_create(cx, 0)?;
    root(cx, Value::object(array));
    let mut count = 0u32;
    loop {
        let result = regexp_exec(cx, object, string)?;
        if result.is_null() {
            return Ok(if count == 0 {
                Value::NULL
            } else {
                Value::object(array)
            });
        }
        root(cx, result);
        let matched = matched_text(cx, result)?;
        let key = internal::index_key(cx, count)?;
        internal::create_data_property_or_throw(cx, array, key, Value::string(matched))?;
        count += 1;
        if cx.heap.string_len(matched) == 0 {
            advance_empty(cx, object, string, unicode)?;
        }
    }
}

/// `RegExp.prototype[Symbol.matchAll](string)`.
pub(super) fn symbol_match_all(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_object(cx, &site)?;
    let string = site.arg(cx, 0);
    let string = to_string_id(cx, string)?;
    root(cx, Value::string(string));
    let flags = flags_text(cx, object)?;
    let flags_value = string_units(cx, &flags)?;
    root(cx, flags_value);
    let constructor = Value::object(cx.realm.intrinsic(Intrinsic::RegExp));
    let matcher = crate::vm::construct(
        cx,
        constructor,
        &[Value::object(object), flags_value],
        constructor,
    )?;
    root(cx, matcher);
    let matcher_object = matcher.as_object().expect("a RegExp");
    let index = last_index(cx, object)?;
    set_last_index(cx, matcher_object, index_value(index))?;
    let global = has(&flags, b'g');
    let unicode = has(&flags, b'u') || has(&flags, b'v');
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpStringIteratorPrototype);
    cx.heap
        .alloc_internal(
            ObjectKind::Builtin,
            InternalTag::RegExpStringIterator,
            Some(prototype),
            0,
            &[
                matcher,
                Value::string(string),
                Value::bool(global),
                Value::bool(unicode),
                Value::FALSE,
            ],
            Default::default(),
            0,
        )
        .map(Value::object)
        .map_err(|error| error::heap_error(cx, error))
}

/// `%RegExpStringIteratorPrototype%.next`.
pub(super) fn string_iterator_next(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let this = site.this(cx);
    let Some(iterator) = this
        .as_object()
        .filter(|&object| cx.heap.internal_tag(object) == InternalTag::RegExpStringIterator)
    else {
        return Err(error::object_expected(cx, "RegExp String Iterator"));
    };
    let slots = cx.heap.internal(iterator).slots.clone();
    if slots[4] == Value::TRUE {
        return iter::result_object(cx, Value::UNDEFINED, true);
    }
    let matcher = slots[0].as_object().expect("a matcher");
    let string = slots[1].as_string().expect("a string");
    let result = regexp_exec(cx, matcher, string)?;
    if result.is_null() {
        cx.heap.set_internal_slot(iterator, 4, Value::TRUE);
        return iter::result_object(cx, Value::UNDEFINED, true);
    }
    root(cx, result);
    if slots[2] != Value::TRUE {
        cx.heap.set_internal_slot(iterator, 4, Value::TRUE);
        return iter::result_object(cx, result, false);
    }
    let matched = matched_text(cx, result)?;
    if cx.heap.string_len(matched) == 0 {
        advance_empty(cx, matcher, string, slots[3] == Value::TRUE)?;
    }
    iter::result_object(cx, result, false)
}

/// `RegExp.prototype[Symbol.replace](string, replaceValue)`.
pub(super) fn symbol_replace(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_object(cx, &site)?;
    let string = site.arg(cx, 0);
    let string = to_string_id(cx, string)?;
    root(cx, Value::string(string));
    let length = cx.heap.string_len(string);
    let replace_value = site.arg(cx, 1);
    let functional = ops::is_callable(cx.heap, replace_value);
    let replacement = if functional {
        None
    } else {
        Some(to_string_id(cx, replace_value)?)
    };
    // Unobservably the generic path's work: every flag getter and `exec`
    // are the intrinsics (QuickJS's string-replacement fast path checks
    // only `flags`, `global` and `unicode`, so it skips reads of the
    // others' own getters).
    if let Some(flags) = pristine_exec_flags(cx, object) {
        return match replacement {
            Some(repl_string) => replace_pristine_string(cx, object, string, flags, repl_string),
            None => replace_pristine_functional(cx, object, string, flags, replace_value),
        };
    }
    let replacement_units = replacement.map(|id| units(cx, id));
    let flags = flags_text(cx, object)?;
    let global = has(&flags, b'g');
    let unicode = has(&flags, b'u') || has(&flags, b'v');
    if global {
        set_last_index(cx, object, Value::int32(0))?;
    }
    let mut results = Vec::new();
    loop {
        let result = regexp_exec(cx, object, string)?;
        if result.is_null() {
            break;
        }
        root(cx, result);
        results.push(result);
        if !global {
            break;
        }
        let matched = matched_text(cx, result)?;
        if cx.heap.string_len(matched) == 0 {
            advance_empty(cx, object, string, unicode)?;
        }
    }
    let text = units(cx, string);
    let mut accumulated: Vec<u16> = Vec::with_capacity(text.len());
    let mut next_position = 0usize;
    for result in results {
        let result_object = result.as_object().expect("a match result");
        // QuickJS's `js_get_length32`: `ToUint32(Get(result, "length"))`.
        let result_length =
            internal::get_property(cx, result_object, Names::key(cx.realm.names.length))?;
        let result_length = crate::vm::number::to_uint32(ops::to_number(cx, result_length)?);
        let capture_count = result_length.saturating_sub(1);
        let matched = matched_text(cx, result)?;
        root(cx, Value::string(matched));
        let matched_units = units(cx, matched);
        let index = internal::get_property(cx, result_object, Names::key(cx.realm.names.index))?;
        let position =
            internal::to_integer_or_infinity(cx, index)?.clamp(0.0, length as f64) as usize;
        let mut captures: Vec<Value> = Vec::new();
        for n in 1..=capture_count {
            let key = internal::number_key(cx, n as f64)?;
            let capture = internal::get_property(cx, result_object, key)?;
            let capture = if capture.is_undefined() {
                capture
            } else {
                ops::to_string(cx, capture)?
            };
            root(cx, capture);
            captures.push(capture);
        }
        let groups = internal::get_property(cx, result_object, Names::key(cx.realm.names.groups))?;
        root(cx, groups);
        let replaced: Vec<u16> = if functional {
            let mut args = vec![Value::string(matched)];
            args.extend_from_slice(&captures);
            args.push(index_value(position as u64));
            args.push(Value::string(string));
            if !groups.is_undefined() {
                args.push(groups);
            }
            // QuickJS calls the function through `apply` over the array.
            if args.len() > 65_534 {
                return Err(error::range_error(
                    cx,
                    "too many arguments in function call (only 65534 allowed)",
                ));
            }
            let value = crate::vm::call(cx, replace_value, Value::UNDEFINED, &args)?;
            let value = to_string_id(cx, value)?;
            units(cx, value)
        } else {
            let groups = if groups.is_undefined() {
                None
            } else {
                Some(internal::to_object(cx, groups)?)
            };
            let capture_units: Vec<Option<Vec<u16>>> = captures
                .iter()
                .map(|capture| capture.as_string().map(|id| units(cx, id)))
                .collect();
            let replacement = replacement_units.as_deref().unwrap_or(&[]);
            substitute_with_groups(
                cx,
                &text,
                position,
                &matched_units,
                &capture_units,
                groups,
                replacement,
            )?
        };
        if position >= next_position {
            accumulated.extend_from_slice(&text[next_position..position]);
            accumulated.extend(replaced);
            next_position = position + matched_units.len();
        }
    }
    if next_position < text.len() {
        accumulated.extend_from_slice(&text[next_position..]);
    }
    string_units(cx, &accumulated)
}

/// The flags of an unmodified `%RegExp%` instance whose `exec` is the
/// intrinsic one and whose program has no named groups: then `RegExpExec`'s
/// result arrays are fresh, ordinary and unobservable, and the protocol
/// methods may work from the matcher's captures directly.
#[inline]
fn pristine_exec_flags_with(
    cx: &Cx<'_>,
    object: ObjectId,
    cache: &RegExpFlagCache,
) -> Option<RegExpFlags> {
    let heap = &*cx.heap;
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let header = heap.header(object);
    if header.kind != ObjectKind::RegExp
        || Some(header.shape) != cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
        || heap.prototype_of(object) != Some(prototype)
        || !cache.is_proto_pristine(heap, prototype)
    {
        return None;
    }
    let compiled = heap.regexps.program(header.payload);
    if compiled.group_names().is_some() {
        return None;
    }
    Some(compiled.flags())
}

#[inline]
fn pristine_exec_flags(cx: &Cx<'_>, object: ObjectId) -> Option<RegExpFlags> {
    let cache = cx.realm.regexp_flags.get()?;
    pristine_exec_flags_with(cx, object, cache)
}

/// Whether `object` is an unmodified `%RegExp%` instance whose `exec` is the
/// intrinsic one. Unlike `pristine_exec_flags`, this does not depend on
/// `RegExp.prototype.flags` or the individual flag getters (used by
/// `@@search`, which never reads `flags`).
#[inline]
fn pristine_exec_only(cx: &Cx<'_>, object: ObjectId) -> bool {
    let Some(cache) = cx.realm.regexp_flags.get() else {
        return false;
    };
    let heap = &*cx.heap;
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let header = heap.header(object);
    header.kind == ObjectKind::RegExp
        && Some(header.shape) == cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
        && heap.prototype_of(object) == Some(prototype)
        && cache.is_proto_exec_pristine(heap, prototype)
}

#[inline]
fn append_bytes(out: &mut Vec<u8>, slice: &[u8]) -> Result<(), ()> {
    if out
        .len()
        .checked_add(slice.len())
        .is_none_or(|n| n > MAX_STRING)
    {
        return Err(());
    }
    out.extend_from_slice(slice);
    Ok(())
}

#[inline]
fn append_u16s(out: &mut Vec<u16>, slice: &[u16]) -> Result<(), ()> {
    if out
        .len()
        .checked_add(slice.len())
        .is_none_or(|n| n > MAX_STRING)
    {
        return Err(());
    }
    out.extend_from_slice(slice);
    Ok(())
}

/// Latin-1 `GetSubstitution` (when no named groups exist), writing directly
/// into `out` from the matcher's `ScratchLease` with zero intermediate allocations.
fn substitution_latin1(
    string: &[u8],
    position: usize,
    matched: &[u8],
    lease: &ScratchLease<'_>,
    replacement: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), ()> {
    let num_captures = lease.capture_count().saturating_sub(1);
    let mut at = 0;
    while at < replacement.len() {
        let Some(rel) = replacement[at..].iter().position(|&b| b == b'$') else {
            return append_bytes(out, &replacement[at..]);
        };
        if rel > 0 {
            append_bytes(out, &replacement[at..at + rel])?;
            at += rel;
        }
        if at + 1 == replacement.len() {
            return append_bytes(out, b"$");
        }
        let next = replacement[at + 1];
        match next {
            b'$' => {
                append_bytes(out, b"$")?;
                at += 2;
            }
            b'&' => {
                append_bytes(out, matched)?;
                at += 2;
            }
            b'`' => {
                append_bytes(out, &string[..position.min(string.len())])?;
                at += 2;
            }
            b'\'' => {
                let end = (position + matched.len()).min(string.len());
                append_bytes(out, &string[end..])?;
                at += 2;
            }
            b'0'..=b'9' => {
                let first = usize::from(next - b'0');
                let two = replacement
                    .get(at + 2)
                    .filter(|&&b| b.is_ascii_digit())
                    .map(|&b| first * 10 + usize::from(b - b'0'));
                let (index, width) = match two {
                    Some(index) if index >= 1 && index <= num_captures => (index, 3),
                    _ => (first, 2),
                };
                if index >= 1 && index <= num_captures {
                    if let Some(range) = lease.capture(index) {
                        append_bytes(out, &string[range])?;
                    }
                    at += width;
                } else {
                    append_bytes(out, b"$")?;
                    at += 1;
                }
            }
            _ => {
                append_bytes(out, b"$")?;
                at += 1;
            }
        }
    }
    Ok(())
}

/// UTF-16 `GetSubstitution` (when no named groups exist), reading captures
/// directly from `ScratchLease` into `out`.
fn substitution_utf16(
    string: &[u16],
    position: usize,
    matched: &[u16],
    lease: &ScratchLease<'_>,
    replacement: &[u16],
    out: &mut Vec<u16>,
) -> Result<(), ()> {
    let dollar = u16::from(b'$');
    let num_captures = lease.capture_count().saturating_sub(1);
    let mut at = 0;
    while at < replacement.len() {
        let Some(rel) = replacement[at..].iter().position(|&u| u == dollar) else {
            return append_u16s(out, &replacement[at..]);
        };
        if rel > 0 {
            append_u16s(out, &replacement[at..at + rel])?;
            at += rel;
        }
        if at + 1 == replacement.len() {
            return append_u16s(out, &[dollar]);
        }
        let next = replacement[at + 1];
        let is_digit = |u: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&u);
        if next == dollar {
            append_u16s(out, &[dollar])?;
            at += 2;
        } else if next == u16::from(b'&') {
            append_u16s(out, matched)?;
            at += 2;
        } else if next == u16::from(b'`') {
            append_u16s(out, &string[..position.min(string.len())])?;
            at += 2;
        } else if next == u16::from(b'\'') {
            let end = (position + matched.len()).min(string.len());
            append_u16s(out, &string[end..])?;
            at += 2;
        } else if is_digit(next) {
            let first = usize::from(next - u16::from(b'0'));
            let two = replacement
                .get(at + 2)
                .filter(|&&u| is_digit(u))
                .map(|&u| first * 10 + usize::from(u - u16::from(b'0')));
            let (index, width) = match two {
                Some(index) if index >= 1 && index <= num_captures => (index, 3),
                _ => (first, 2),
            };
            if index >= 1 && index <= num_captures {
                if let Some(range) = lease.capture(index) {
                    append_u16s(out, &string[range])?;
                }
                at += width;
            } else {
                append_u16s(out, &[dollar])?;
                at += 1;
            }
        } else {
            append_u16s(out, &[dollar])?;
            at += 1;
        }
    }
    Ok(())
}

enum ReplaceOutcome {
    Unchanged,
    OneByte,
    TwoByte(Vec<u16>),
    TooLong,
}

const MAX_RETAINED_REPLACE_BUF: usize = 64 * 1024;

fn substitution_latin1_no_captures(
    string: &[u8],
    position: usize,
    matched: &[u8],
    replacement: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), ()> {
    let mut at = 0;
    while at < replacement.len() {
        let Some(rel) = replacement[at..].iter().position(|&b| b == b'$') else {
            return append_bytes(out, &replacement[at..]);
        };
        if rel > 0 {
            append_bytes(out, &replacement[at..at + rel])?;
            at += rel;
        }
        if at + 1 == replacement.len() {
            return append_bytes(out, b"$");
        }
        match replacement[at + 1] {
            b'$' => {
                append_bytes(out, b"$")?;
                at += 2;
            }
            b'&' => {
                append_bytes(out, matched)?;
                at += 2;
            }
            b'`' => {
                append_bytes(out, &string[..position.min(string.len())])?;
                at += 2;
            }
            b'\'' => {
                let end = (position + matched.len()).min(string.len());
                append_bytes(out, &string[end..])?;
                at += 2;
            }
            _ => {
                append_bytes(out, b"$")?;
                at += 1;
            }
        }
    }
    Ok(())
}

/// Polled literal substring search on Latin-1 bytes: uses the unpolled SWAR
/// fast path directly for slices up to 4096 bytes and checks `interrupt` every
/// 4096 bytes on longer non-matching scans.
#[inline]
fn find_literal_bytes_polled(
    bytes: &[u8],
    needle: &[u8],
    pos: usize,
    interrupt: &core::sync::atomic::AtomicBool,
) -> Result<Option<usize>, ExecError> {
    const CHUNK: usize = 4096;
    if bytes.len().saturating_sub(pos) <= CHUNK {
        return Ok(oxide_regexp::find_literal_bytes(bytes, needle, pos));
    }
    let nlen = needle.len();
    if nlen == 0 {
        return Ok((pos <= bytes.len()).then_some(pos));
    }
    let last_start = match bytes.len().checked_sub(nlen) {
        Some(last) if pos <= last => last,
        _ => return Ok(None),
    };
    let mut scan = pos;
    while scan <= last_start {
        let win_last = last_start.min(scan.saturating_add(CHUNK - 1));
        let win_end = win_last + nlen;
        if let Some(found) = oxide_regexp::find_literal_bytes(&bytes[..win_end], needle, scan) {
            return Ok(Some(found));
        }
        scan = win_last + 1;
        if scan <= last_start && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
            return Err(ExecError::Interrupted);
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn replace_stream_latin1(
    compiled: &CompiledRegExp,
    bytes: &[u8],
    repl_bytes: &[u8],
    global: bool,
    start_pos: usize,
    scratch: &mut oxide_regexp::ScratchCache,
    interrupt: &core::sync::atomic::AtomicBool,
    accumulated: &mut Vec<u8>,
) -> Result<(ReplaceOutcome, Option<usize>), ExecError> {
    let has_dollar = repl_bytes.contains(&b'$');
    let need_captures = has_dollar && compiled.capture_count() > 1;
    let len = bytes.len();
    accumulated.clear();
    let mut next_position = 0usize;
    let mut pos = start_pos;
    let mut last_end: Option<usize> = None;

    // Fast direct streaming path without `ScratchLease` RefCell borrow/drop.
    if !need_captures {
        if !has_dollar && let Some(needle) = compiled.exact_literal_latin1_unanchored() {
            let nlen = needle.len();
            let repl_empty = repl_bytes.is_empty();
            let mut iters = 0usize;
            while let Some(m_start) = find_literal_bytes_polled(bytes, needle, pos, interrupt)? {
                let m_end = m_start + nlen;
                if last_end.is_none() {
                    accumulated.reserve(len);
                }
                last_end = Some(m_end);
                if append_bytes(accumulated, &bytes[next_position..m_start]).is_err() {
                    return Ok((ReplaceOutcome::TooLong, last_end));
                }
                if !repl_empty && append_bytes(accumulated, repl_bytes).is_err() {
                    return Ok((ReplaceOutcome::TooLong, last_end));
                }
                next_position = m_end;
                if !global {
                    break;
                }
                iters = iters.wrapping_add(1);
                if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                    return Err(ExecError::Interrupted);
                }
                pos = if m_start == m_end { m_end + 1 } else { m_end };
                if pos > len {
                    break;
                }
            }
            if last_end.is_none() {
                return Ok((ReplaceOutcome::Unchanged, None));
            }
            if next_position < len && append_bytes(accumulated, &bytes[next_position..]).is_err() {
                return Ok((ReplaceOutcome::TooLong, last_end));
            }
            return Ok((ReplaceOutcome::OneByte, last_end));
        }

        let repl_empty = repl_bytes.is_empty();
        let mut iters = 0usize;
        while let Some(range) = scratch.find_latin1_atomic(compiled, bytes, pos, interrupt)? {
            let (m_start, m_end) = (range.start, range.end);
            if last_end.is_none() {
                accumulated.reserve(len);
            }
            last_end = Some(m_end);
            if append_bytes(accumulated, &bytes[next_position..m_start]).is_err() {
                return Ok((ReplaceOutcome::TooLong, last_end));
            }
            if !has_dollar {
                if !repl_empty && append_bytes(accumulated, repl_bytes).is_err() {
                    return Ok((ReplaceOutcome::TooLong, last_end));
                }
            } else if substitution_latin1_no_captures(
                bytes,
                m_start,
                &bytes[m_start..m_end],
                repl_bytes,
                accumulated,
            )
            .is_err()
            {
                return Ok((ReplaceOutcome::TooLong, last_end));
            }
            next_position = m_end;
            if !global {
                break;
            }
            iters = iters.wrapping_add(1);
            if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                return Err(ExecError::Interrupted);
            }
            pos = if m_start == m_end { m_end + 1 } else { m_end };
            if pos > len {
                break;
            }
        }
        if last_end.is_none() {
            return Ok((ReplaceOutcome::Unchanged, None));
        }
        if next_position < len && append_bytes(accumulated, &bytes[next_position..]).is_err() {
            return Ok((ReplaceOutcome::TooLong, last_end));
        }
        return Ok((ReplaceOutcome::OneByte, last_end));
    }

    let mut lease = scratch.lease();
    let mut iters = 0usize;
    while lease.exec_latin1(compiled, bytes, pos, || {
        interrupt.load(core::sync::atomic::Ordering::Relaxed)
    })? {
        let range = lease.capture(0).unwrap_or(0..0);
        let (m_start, m_end) = (range.start, range.end);
        if last_end.is_none() {
            accumulated.reserve(len);
        }
        last_end = Some(m_end);
        if append_bytes(accumulated, &bytes[next_position..m_start]).is_err()
            || substitution_latin1(
                bytes,
                m_start,
                &bytes[m_start..m_end],
                &lease,
                repl_bytes,
                accumulated,
            )
            .is_err()
        {
            return Ok((ReplaceOutcome::TooLong, last_end));
        }
        next_position = m_end;
        if !global {
            break;
        }
        iters = iters.wrapping_add(1);
        if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
            return Err(ExecError::Interrupted);
        }
        pos = if m_start == m_end { m_end + 1 } else { m_end };
        if pos > len {
            break;
        }
    }
    if last_end.is_none() {
        return Ok((ReplaceOutcome::Unchanged, None));
    }
    if next_position < len && append_bytes(accumulated, &bytes[next_position..]).is_err() {
        return Ok((ReplaceOutcome::TooLong, last_end));
    }
    Ok((ReplaceOutcome::OneByte, last_end))
}

#[allow(clippy::too_many_arguments)]
fn replace_stream_utf16(
    compiled: &CompiledRegExp,
    text: &[u16],
    repl: &[u16],
    global: bool,
    unicode: bool,
    start_pos: usize,
    lease: &mut ScratchLease<'_>,
    interrupt: &core::sync::atomic::AtomicBool,
) -> Result<(ReplaceOutcome, Option<usize>), ExecError> {
    let dollar = u16::from(b'$');
    let has_dollar = repl.contains(&dollar);
    let need_captures = has_dollar && compiled.capture_count() > 1;
    let len = text.len();
    let mut accumulated: Vec<u16> = Vec::new();
    let mut next_position = 0usize;
    let mut pos = start_pos;
    let mut last_end: Option<usize> = None;
    let mut iters = 0usize;
    loop {
        let (m_start, m_end) = if !need_captures {
            match lease.find_utf16(compiled, text, pos, || {
                interrupt.load(core::sync::atomic::Ordering::Relaxed)
            })? {
                Some(range) => (range.start, range.end),
                None => break,
            }
        } else if lease.exec_utf16(compiled, text, pos, || {
            interrupt.load(core::sync::atomic::Ordering::Relaxed)
        })? {
            let range = lease.capture(0).unwrap_or(0..0);
            (range.start, range.end)
        } else {
            break;
        };
        if last_end.is_none() {
            accumulated.reserve(len);
        }
        last_end = Some(m_end);
        if append_u16s(&mut accumulated, &text[next_position..m_start]).is_err() {
            return Ok((ReplaceOutcome::TooLong, last_end));
        }
        if !has_dollar {
            if append_u16s(&mut accumulated, repl).is_err() {
                return Ok((ReplaceOutcome::TooLong, last_end));
            }
        } else if substitution_utf16(
            text,
            m_start,
            &text[m_start..m_end],
            lease,
            repl,
            &mut accumulated,
        )
        .is_err()
        {
            return Ok((ReplaceOutcome::TooLong, last_end));
        }
        next_position = m_end;
        if !global {
            break;
        }
        iters = iters.wrapping_add(1);
        if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
            return Err(ExecError::Interrupted);
        }
        pos = if m_start == m_end {
            advance_utf16(text, m_end, unicode)
        } else {
            m_end
        };
        if pos > len {
            break;
        }
    }
    if last_end.is_none() {
        return Ok((ReplaceOutcome::Unchanged, None));
    }
    if next_position < len && append_u16s(&mut accumulated, &text[next_position..]).is_err() {
        return Ok((ReplaceOutcome::TooLong, last_end));
    }
    Ok((ReplaceOutcome::TwoByte(accumulated), last_end))
}

/// `RegExp.prototype[Symbol.replace]` for a pristine expression with a string
/// replacement: streams matches directly into a Latin-1 or UTF-16 buffer using
/// a single `ScratchLease`, avoiding UTF-16 widening/narrowing on one-byte
/// strings and skipping capture tracking when the replacement has no `$`.
fn replace_pristine_string(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    flags: RegExpFlags,
    repl_string: StringId,
) -> Result<Value, Throw> {
    let global = flags.contains(RegExpFlags::GLOBAL);
    let unicode = flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
    let li_slot = last_index_slot(cx, object);
    let (moves, start_pos) = if global {
        match li_slot {
            Some(slot) => cx.heap.set_slot(object, slot, Value::int32(0)),
            None => set_last_index(cx, object, Value::int32(0))?,
        }
        (true, 0usize)
    } else {
        // `ToLength(lastIndex)` may run user JS (and even call `compile`).
        let start = match li_slot {
            Some(slot) => {
                let v = cx.heap.get_slot(object, slot);
                if let Some(i) = v.as_int32()
                    && i >= 0
                {
                    i as u64
                } else {
                    internal::to_length(cx, v)?
                }
            }
            None => last_index(cx, object)?,
        };
        let flags_now = flags_of(cx, object);
        let moves =
            flags_now.contains(RegExpFlags::GLOBAL) || flags_now.contains(RegExpFlags::STICKY);
        let start = if moves { start } else { 0 };
        let len = cx.heap.string_len(string) as u64;
        if start > len {
            if moves {
                set_last_index(cx, object, Value::int32(0))?;
            }
            return Ok(Value::string(string));
        }
        (moves, start as usize)
    };
    let program = cx.heap.header(object).payload;
    let compiled = cx.heap.regexps.program(program);
    let mut replace_buf = core::mem::take(&mut cx.host.regexp_replace_buf);
    let result = match (
        cx.heap.string(string).repr(),
        cx.heap.string(repl_string).repr(),
    ) {
        (StringRepr::OneByte(bytes), StringRepr::OneByte(repl_bytes)) => replace_stream_latin1(
            compiled,
            bytes,
            repl_bytes,
            global,
            start_pos,
            &mut cx.host.regexp_scratch,
            &cx.host.interrupt,
            &mut replace_buf,
        ),
        (StringRepr::TwoByte(text), StringRepr::TwoByte(repl)) => {
            let mut lease = cx.host.regexp_scratch.lease();
            replace_stream_utf16(
                compiled,
                text,
                repl,
                global,
                unicode,
                start_pos,
                &mut lease,
                &cx.host.interrupt,
            )
        }
        (StringRepr::TwoByte(text), StringRepr::OneByte(repl_bytes)) => {
            let repl: Vec<u16> = repl_bytes.iter().map(|&b| u16::from(b)).collect();
            let mut lease = cx.host.regexp_scratch.lease();
            replace_stream_utf16(
                compiled,
                text,
                &repl,
                global,
                unicode,
                start_pos,
                &mut lease,
                &cx.host.interrupt,
            )
        }
        (StringRepr::OneByte(bytes), StringRepr::TwoByte(repl)) => {
            let text: Vec<u16> = bytes.iter().map(|&b| u16::from(b)).collect();
            let mut lease = cx.host.regexp_scratch.lease();
            replace_stream_utf16(
                compiled,
                &text,
                repl,
                global,
                unicode,
                start_pos,
                &mut lease,
                &cx.host.interrupt,
            )
        }
    };
    let (outcome, last_end) = match result {
        Ok(pair) => pair,
        Err(failure) => {
            if replace_buf.capacity() <= MAX_RETAINED_REPLACE_BUF {
                replace_buf.clear();
                cx.host.regexp_replace_buf = replace_buf;
            }
            return Err(exec_error(cx, failure));
        }
    };
    if !global && moves {
        let next = last_end.map_or(Value::int32(0), |end| index_value(end as u64));
        if let Err(err) = set_last_index(cx, object, next) {
            if replace_buf.capacity() <= MAX_RETAINED_REPLACE_BUF {
                replace_buf.clear();
                cx.host.regexp_replace_buf = replace_buf;
            }
            return Err(err);
        }
    }
    let value = match outcome {
        ReplaceOutcome::Unchanged => Ok(Value::string(string)),
        ReplaceOutcome::OneByte => string_latin1_slice(cx, &replace_buf),
        ReplaceOutcome::TwoByte(units) => string_units(cx, &units),
        ReplaceOutcome::TooLong => Err(error::string_too_long(cx)),
    };
    if replace_buf.capacity() <= MAX_RETAINED_REPLACE_BUF {
        replace_buf.clear();
        cx.host.regexp_replace_buf = replace_buf;
    }
    value
}

/// `RegExp.prototype[Symbol.replace]` for a pristine expression with a
/// replacement function: collects all matches in one `ScratchLease`, resets
/// `lastIndex`, then invokes the callback per match.
fn replace_pristine_functional(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    flags: RegExpFlags,
    replace_value: Value,
) -> Result<Value, Throw> {
    let global = flags.contains(RegExpFlags::GLOBAL);
    let unicode = flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
    let mut matches: Vec<Captures> = Vec::new();
    if global {
        set_last_index(cx, object, Value::int32(0))?;
        let program = cx.heap.header(object).payload;
        let compiled = cx.heap.regexps.program(program);
        let interrupt = &cx.host.interrupt;
        let mut lease = cx.host.regexp_scratch.lease();
        let res: Result<(), ExecError> = (|| {
            match cx.heap.string(string).repr() {
                StringRepr::OneByte(bytes) => {
                    let len = bytes.len();
                    let mut pos = 0usize;
                    let mut iters = 0usize;
                    while lease.exec_latin1(compiled, bytes, pos, || {
                        interrupt.load(core::sync::atomic::Ordering::Relaxed)
                    })? {
                        let found = Captures::from_lease(&lease);
                        let (m_start, m_end) = found.get(0).unwrap_or((0, 0));
                        matches.push(found);
                        iters = iters.wrapping_add(1);
                        if (iters & 63) == 0
                            && interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(ExecError::Interrupted);
                        }
                        pos = if m_start == m_end { m_end + 1 } else { m_end };
                        if pos > len {
                            break;
                        }
                    }
                }
                StringRepr::TwoByte(text) => {
                    let len = text.len();
                    let mut pos = 0usize;
                    let mut iters = 0usize;
                    while lease.exec_utf16(compiled, text, pos, || {
                        interrupt.load(core::sync::atomic::Ordering::Relaxed)
                    })? {
                        let found = Captures::from_lease(&lease);
                        let (m_start, m_end) = found.get(0).unwrap_or((0, 0));
                        matches.push(found);
                        iters = iters.wrapping_add(1);
                        if (iters & 63) == 0
                            && interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(ExecError::Interrupted);
                        }
                        pos = if m_start == m_end {
                            advance_utf16(text, m_end, unicode)
                        } else {
                            m_end
                        };
                        if pos > len {
                            break;
                        }
                    }
                }
            }
            Ok(())
        })();
        drop(lease);
        if let Err(failure) = res {
            return Err(exec_error(cx, failure));
        }
    } else if let Some(found) = builtin_match(cx, object, string)? {
        matches.push(found);
    }
    if matches.is_empty() {
        return Ok(Value::string(string));
    }
    let text = units(cx, string);
    let mut accumulated: Vec<u16> = Vec::with_capacity(text.len());
    let mut next_position = 0usize;
    for found in matches {
        let captures = found.as_slice();
        let (m_start, m_end) = found.get(0).unwrap_or((0, 0));
        let mark = cx.heap.roots().mark();
        let mut args = Vec::with_capacity(captures.len() + 2);
        for &(cap_start, cap_end) in captures {
            let value = if cap_start != u32::MAX {
                substring_value(cx, string, cap_start as usize, cap_end as usize)?
            } else {
                Value::UNDEFINED
            };
            root(cx, value);
            args.push(value);
        }
        args.push(index_value(m_start as u64));
        args.push(Value::string(string));
        let value = crate::vm::call(cx, replace_value, Value::UNDEFINED, &args);
        cx.heap.roots().truncate(mark);
        let value = to_string_id(cx, value?)?;
        let replaced = units(cx, value);
        if m_start >= next_position {
            accumulated.extend_from_slice(&text[next_position..m_start]);
            accumulated.extend(replaced);
            next_position = m_end;
        }
        if accumulated.len() > MAX_STRING {
            return Err(error::string_too_long(cx));
        }
    }
    if next_position < text.len() {
        accumulated.extend_from_slice(&text[next_position..]);
    }
    string_units(cx, &accumulated)
}

/// `GetSubstitution` with a `groups` object read for `$<name>`.
fn substitute_with_groups(
    cx: &mut Cx<'_>,
    text: &[u16],
    position: usize,
    matched: &[u16],
    captures: &[Option<Vec<u16>>],
    groups: Option<ObjectId>,
    replacement: &[u16],
) -> Result<Vec<u16>, Throw> {
    let Some(groups) = groups else {
        return substitution(text, position, matched, captures, &|_| None, replacement)
            .ok_or_else(|| error::string_too_long(cx));
    };
    // `Get` may run getters, which `substitution`'s callback cannot: a first
    // pass records the `$<name>` tokens in order, each is then read (and
    // converted) once per token as QuickJS does, and a second pass
    // consumes the values in that order.
    let names = core::cell::RefCell::new(Vec::<Vec<u16>>::new());
    let record = |name: &[u16]| -> Option<Option<Vec<u16>>> {
        names.borrow_mut().push(name.to_vec());
        Some(None)
    };
    let _ = substitution(text, position, matched, captures, &record, replacement);
    let mut values = Vec::new();
    for name in names.into_inner() {
        let key = cx
            .heap
            .property_key_units(&name)
            .map_err(|error| error::heap_error(cx, error))?;
        let value = internal::get_property(cx, groups, key)?;
        values.push(if value.is_undefined() {
            None
        } else {
            let value = to_string_id(cx, value)?;
            Some(units(cx, value))
        });
    }
    let next = core::cell::Cell::new(0usize);
    let lookup = |_: &[u16]| -> Option<Option<Vec<u16>>> {
        let index = next.get();
        next.set(index + 1);
        Some(values.get(index).cloned().flatten())
    };
    substitution(text, position, matched, captures, &lookup, replacement)
        .ok_or_else(|| error::string_too_long(cx))
}

fn symbol_search_pristine(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
) -> Result<Value, Throw> {
    // On a pristine RegExp, saving `lastIndex`, setting it to 0, running
    // intrinsic `exec` at 0, and restoring `lastIndex` has net identity on
    // `lastIndex` and never calls user JS.
    let program = cx.heap.header(object).payload;
    match run_span(cx, program, string, 0)? {
        Some((start, _)) => Ok(Value::int32(start as i32)),
        None => Ok(Value::int32(-1)),
    }
}

/// `RegExp.prototype[Symbol.search](string)`.
pub(super) fn symbol_search(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_object(cx, &site)?;
    let string = site.arg(cx, 0);
    let string = to_string_id(cx, string)?;
    if pristine_exec_only(cx, object) {
        return symbol_search_pristine(cx, object, string);
    }
    let key = Names::key(cx.realm.names.last_index);
    let previous = internal::get_property(cx, object, key)?;
    root(cx, previous);
    if !internal::same_value(cx, previous, Value::int32(0)) {
        set_last_index(cx, object, Value::int32(0))?;
    }
    let result = regexp_exec(cx, object, string)?;
    root(cx, result);
    let current = internal::get_property(cx, object, key)?;
    if !internal::same_value(cx, current, previous) {
        set_last_index(cx, object, previous)?;
    }
    match result.as_object() {
        None => Ok(Value::int32(-1)),
        Some(result) => internal::get_property(cx, result, Names::key(cx.realm.names.index)),
    }
}

fn symbol_split_pristine(
    cx: &mut Cx<'_>,
    object: ObjectId,
    string: StringId,
    flags: RegExpFlags,
    limit: usize,
) -> Result<Value, Throw> {
    if limit == 0 {
        return internal::array_create(cx, 0).map(Value::object);
    }
    let unicode = flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
    let program = cx.heap.header(object).payload;
    let size = cx.heap.string_len(string);
    if size == 0 {
        let matched = run_span(cx, program, string, 0)?.is_some();
        return if matched {
            internal::array_create(cx, 0).map(Value::object)
        } else {
            internal::array_from_list(cx, &[Value::string(string)]).map(Value::object)
        };
    }
    let compiled = cx.heap.regexps.program(program);
    let has_captures = compiled.capture_count() > 1;
    let interrupt = &cx.host.interrupt;
    let mut lease = cx.host.regexp_scratch.lease();
    let mut spans: Vec<Option<(usize, usize)>> = Vec::new();
    let (mut p, mut q) = (0usize, 0usize);
    let mut iters = 0usize;
    let res: Result<(), ExecError> = (|| {
        match cx.heap.string(string).repr() {
            StringRepr::OneByte(bytes) => {
                while q < size {
                    let (m_start, m_end) = if !has_captures {
                        match lease.find_latin1_fast(compiled, bytes, q, || {
                            interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        })? {
                            Some(range) => (range.start, range.end),
                            None => break,
                        }
                    } else if lease.exec_latin1(compiled, bytes, q, || {
                        interrupt.load(core::sync::atomic::Ordering::Relaxed)
                    })? {
                        let range = lease.capture(0).unwrap_or(0..0);
                        (range.start, range.end)
                    } else {
                        break;
                    };
                    q = m_start;
                    if q >= size {
                        break;
                    }
                    let end = m_end.min(size);
                    if end == p {
                        iters = iters.wrapping_add(1);
                        if (iters & 63) == 0
                            && interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(ExecError::Interrupted);
                        }
                        q += 1;
                        continue;
                    }
                    spans.push(Some((p, q)));
                    if spans.len() == limit {
                        break;
                    }
                    p = end;
                    if has_captures {
                        for index in 1..lease.capture_count() {
                            spans.push(lease.capture(index).map(|r| (r.start, r.end)));
                            if spans.len() == limit {
                                break;
                            }
                        }
                        if spans.len() == limit {
                            break;
                        }
                    }
                    iters = iters.wrapping_add(1);
                    if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                        return Err(ExecError::Interrupted);
                    }
                    q = p;
                }
            }
            StringRepr::TwoByte(units) => {
                while q < size {
                    let (m_start, m_end) = if !has_captures {
                        match lease.find_utf16(compiled, units, q, || {
                            interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        })? {
                            Some(range) => (range.start, range.end),
                            None => break,
                        }
                    } else if lease.exec_utf16(compiled, units, q, || {
                        interrupt.load(core::sync::atomic::Ordering::Relaxed)
                    })? {
                        let range = lease.capture(0).unwrap_or(0..0);
                        (range.start, range.end)
                    } else {
                        break;
                    };
                    q = m_start;
                    if q >= size {
                        break;
                    }
                    let end = m_end.min(size);
                    if end == p {
                        iters = iters.wrapping_add(1);
                        if (iters & 63) == 0
                            && interrupt.load(core::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(ExecError::Interrupted);
                        }
                        q = advance_utf16(units, q, unicode);
                        continue;
                    }
                    spans.push(Some((p, q)));
                    if spans.len() == limit {
                        break;
                    }
                    p = end;
                    if has_captures {
                        for index in 1..lease.capture_count() {
                            spans.push(lease.capture(index).map(|r| (r.start, r.end)));
                            if spans.len() == limit {
                                break;
                            }
                        }
                        if spans.len() == limit {
                            break;
                        }
                    }
                    iters = iters.wrapping_add(1);
                    if (iters & 63) == 0 && interrupt.load(core::sync::atomic::Ordering::Relaxed) {
                        return Err(ExecError::Interrupted);
                    }
                    q = p;
                }
            }
        }
        Ok(())
    })();
    drop(lease);
    if let Err(failure) = res {
        return Err(exec_error(cx, failure));
    }
    if spans.len() < limit {
        spans.push(Some((p, size)));
    }
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    let array = cx
        .heap
        .alloc_array(Some(prototype), spans.len() as u32)
        .map_err(|error| error::heap_error(cx, error))?;
    root(cx, Value::object(array));
    for span in spans {
        let value = match span {
            Some((start, end)) => substring_value(cx, string, start, end)?,
            None => Value::UNDEFINED,
        };
        cx.heap
            .push_element(array, value)
            .map_err(|error| error::heap_error(cx, error))?;
    }
    Ok(Value::object(array))
}

/// Converts `limit` to `u32` without running JS, throwing, or triggering GC.
/// Returns `None` for any value whose `ToUint32` conversion may invoke user
/// code or throw (objects, symbols, bigints, strings).
#[inline]
fn pure_uint32_limit(value: Value) -> Option<usize> {
    if value.is_undefined() {
        Some(u32::MAX as usize)
    } else if let Some(n) = value.as_int32() {
        Some(n as u32 as usize)
    } else if value.is_double() {
        Some(crate::vm::number::to_uint32(f64::from_bits(value.bits())) as usize)
    } else if let Some(b) = value.as_bool() {
        Some(usize::from(b))
    } else if value.is_null() {
        Some(0)
    } else {
        None
    }
}

/// `RegExp.prototype[Symbol.split](string, limit)`.
pub(super) fn symbol_split(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_object(cx, &site)?;
    let string = site.arg(cx, 0);
    let string = to_string_id(cx, string)?;
    root(cx, Value::string(string));
    let limit_value = site.arg(cx, 1);
    let pure_limit = pure_uint32_limit(limit_value);
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let pristine_before_flags = cx.realm.regexp_flags.get().is_some_and(|cache| {
        let heap = &*cx.heap;
        let header = heap.header(object);
        header.kind == ObjectKind::RegExp
            && Some(header.shape) == cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
            && heap.prototype_of(object) == Some(prototype)
            && cache.is_proto_pristine(heap, prototype)
    });
    if let Some(limit) = pure_limit
        && pristine_before_flags
    {
        let compiled = cx.heap.regexps.program(cx.heap.header(object).payload);
        let flags = compiled.flags();
        if compiled.group_names().is_none() && !flags.contains(RegExpFlags::STICKY) {
            return symbol_split_pristine(cx, object, string, flags, limit);
        }
    }
    let mut flags = flags_text(cx, object)?;
    let unicode = has(&flags, b'u') || has(&flags, b'v');
    // Only elide the independent sticky splitter when `object` and
    // `RegExp.prototype` (`exec`, `flags`, and all 8 flag getters) were
    // ALREADY pristine before `flags_text` ran (so a custom `flags` getter
    // that restores the original descriptor and returns different flags cannot
    // reuse `object`'s original program) and `limit` cannot execute user JS.
    let searcher = if pristine_before_flags && pure_limit.is_some() && !has(&flags, b'y') {
        Some(cx.heap.header(object).payload)
    } else {
        None
    };
    if !has(&flags, b'y') {
        flags.push(u16::from(b'y'));
    }
    // Construct and GC-root an independent sticky splitter BEFORE converting
    // `limit`, so re-entrant `limit.valueOf()` cannot mutate the splitter's
    // pattern/flags, observe `this === object`, or invalidate a raw program ID.
    let splitter = if searcher.is_some() {
        object
    } else {
        let flags_value = string_units(cx, &flags)?;
        root(cx, flags_value);
        let constructor = Value::object(cx.realm.intrinsic(Intrinsic::RegExp));
        let splitter = crate::vm::construct(
            cx,
            constructor,
            &[Value::object(object), flags_value],
            constructor,
        )?;
        root(cx, splitter);
        splitter.as_object().expect("a RegExp")
    };
    let limit = match pure_limit {
        Some(limit) => limit,
        None => crate::vm::number::to_uint32(ops::to_number(cx, limit_value)?) as usize,
    };
    let mut parts: Vec<Value> = Vec::new();
    if limit == 0 {
        return internal::array_from_list(cx, &parts).map(Value::object);
    }
    let size = cx.heap.string_len(string);
    if size == 0 {
        let matched = match searcher {
            Some(searcher) => run_span(cx, searcher, string, 0)?.is_some(),
            None => !regexp_exec(cx, splitter, string)?.is_null(),
        };
        if !matched {
            parts.push(Value::string(string));
        }
        return internal::array_from_list(cx, &parts).map(Value::object);
    }
    let fast = cx.heap.object_kind(splitter) == ObjectKind::RegExp && intrinsic_exec(cx, splitter)?;
    let push = |cx: &mut Cx<'_>, parts: &mut Vec<Value>, value: Value| {
        root(cx, value);
        parts.push(value);
    };
    let (mut p, mut q) = (0usize, 0usize);
    let mut split_iters = 0usize;
    'split: while q < size {
        split_iters = split_iters.wrapping_add(1);
        if (split_iters & 63) == 0 {
            error::poll_interrupts(cx)?;
        }
        // The splitter is sticky: a match must start at `q`.
        let (end, captures) = if fast {
            let program = cx.heap.header(splitter).payload;
            let found = match searcher {
                Some(searcher) => match run_captures(cx, searcher, string, q)? {
                    Some(found) => {
                        // The sticky attempts before the match all fail.
                        q = found.get(0).map_or(q, |(start, _)| start);
                        if q >= size {
                            break 'split;
                        }
                        Some(found)
                    }
                    None => break 'split,
                },
                None => run_captures(cx, program, string, q)?,
            };
            match found {
                Some(found) if found.get(0).is_some_and(|(start, _)| start == q) => {
                    let end = found.get(0).map_or(q, |(_, end)| end).min(size);
                    let mut captures = Vec::new();
                    for &(cap_start, cap_end) in &found.as_slice()[1..] {
                        let value = if cap_start != u32::MAX {
                            substring_value(cx, string, cap_start as usize, cap_end as usize)?
                        } else {
                            Value::UNDEFINED
                        };
                        root(cx, value);
                        captures.push(value);
                    }
                    (Some(end), captures)
                }
                _ => (None, Vec::new()),
            }
        } else {
            // QuickJS's order: the captures are read only after the piece
            // before the match is pushed, and only up to the limit.
            set_last_index(cx, splitter, index_value(q as u64))?;
            let result = regexp_exec(cx, splitter, string)?;
            let Some(result_object) = result.as_object() else {
                q = advance(cx, string, q as u64, unicode) as usize;
                continue 'split;
            };
            root(cx, result);
            let end = last_index(cx, splitter)?.min(size as u64) as usize;
            if end == p {
                q = advance(cx, string, q as u64, unicode) as usize;
                continue 'split;
            }
            let piece = substring_value(cx, string, p, q)?;
            push(cx, &mut parts, piece);
            if parts.len() == limit {
                break 'split;
            }
            p = end;
            let count = internal::length_of_array_like(cx, result_object)?;
            for n in 1..count {
                let key = internal::number_key(cx, n as f64)?;
                let value = internal::get_property(cx, result_object, key)?;
                push(cx, &mut parts, value);
                if parts.len() == limit {
                    break 'split;
                }
            }
            q = p;
            continue 'split;
        };
        match end {
            Some(end) if end != p => {
                let piece = substring_value(cx, string, p, q)?;
                push(cx, &mut parts, piece);
                if parts.len() == limit {
                    break 'split;
                }
                p = end;
                for capture in captures {
                    push(cx, &mut parts, capture);
                    if parts.len() == limit {
                        break 'split;
                    }
                }
                q = p;
            }
            _ => q = advance(cx, string, q as u64, unicode) as usize,
        }
    }
    if parts.len() < limit {
        let rest = substring_value(cx, string, p, size)?;
        push(cx, &mut parts, rest);
    }
    internal::array_from_list(cx, &parts).map(Value::object)
}

/// The receiver of a `String.prototype` method that delegates to a
/// `Symbol` method of its argument, when the argument has one.
pub(crate) fn delegate(
    cx: &mut Cx<'_>,
    site: &CallSite,
    protocol: RegExpProtocol,
    args: &[Value],
) -> Result<Option<Value>, Throw> {
    let this = site.this(cx);
    if this.is_undefined() || this.is_null() {
        return Err(error::type_error(cx, "cannot convert to object"));
    }
    // Only an object's method is consulted (a primitive's prototype is
    // not, as of ES2025).
    let argument = site.arg(cx, 0);
    let Some(arg_object) = argument.as_object() else {
        return Ok(None);
    };
    let heap = &*cx.heap;
    let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
    let header = heap.header(arg_object);
    if header.kind == ObjectKind::RegExp
        && Some(header.shape) == cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
        && heap.prototype_of(arg_object) == Some(prototype)
        && let Some(cache) = cx.realm.regexp_flags.get()
        && heap.shape_of(prototype) == cache.shape
    {
        let (_, slot, intrinsic_method) = cache.symbol_slots[protocol as usize];
        let proto_slots = heap.slots_slice(prototype);
        let method = proto_slots[slot as usize];
        if method == Value::object(intrinsic_method)
            && let Some(this_str) = this.as_string()
            && cache.proto_is_pristine(proto_slots)
        {
            let compiled = heap.regexps.program(header.payload);
            if compiled.group_names().is_none() {
                let flags = compiled.flags();
                match protocol {
                    RegExpProtocol::Replace if args.len() == 1 && args[0].as_string().is_some() => {
                        return replace_pristine_string(
                            cx,
                            arg_object,
                            this_str,
                            flags,
                            args[0].as_string().unwrap(),
                        )
                        .map(Some);
                    }
                    RegExpProtocol::Split
                        if !flags.contains(RegExpFlags::STICKY) && args.len() == 1 =>
                    {
                        if let Some(limit) = pure_uint32_limit(args[0]) {
                            return symbol_split_pristine(cx, arg_object, this_str, flags, limit)
                                .map(Some);
                        }
                    }
                    _ => {}
                }
            }
        }
        if ops::is_callable(cx.heap, method) {
            root(cx, method);
            debug_assert!(args.len() <= 2);
            let mut call_args = [this, Value::UNDEFINED, Value::UNDEFINED];
            call_args[1..1 + args.len()].copy_from_slice(args);
            return crate::vm::call(cx, method, argument, &call_args[..1 + args.len()]).map(Some);
        }
    }
    let symbol = protocol.symbol(&cx.realm.symbols);
    let key = WellKnown::key(symbol);
    let Some(method) = internal::get_method(cx, argument, key)? else {
        return Ok(None);
    };
    root(cx, method);
    debug_assert!(args.len() <= 2);
    let mut call_args = [this, Value::UNDEFINED, Value::UNDEFINED];
    call_args[1..1 + args.len()].copy_from_slice(args);
    crate::vm::call(cx, method, argument, &call_args[..1 + args.len()]).map(Some)
}

/// `String.prototype.match`, `matchAll` (`global`) and `search` (22.1.3.13,
/// 22.1.3.14, 22.1.3.22): an object argument's `Symbol` method is read (for
/// `matchAll` after the `g` flag of a regular expression is checked) and
/// called unless undefined; otherwise the receiver is converted and
/// RegExpCreate over the argument (with `"g"` for `matchAll`) has its method
/// invoked.
pub(crate) fn string_match(
    cx: &mut Cx<'_>,
    site: &CallSite,
    protocol: RegExpProtocol,
    global: bool,
) -> Result<Value, Throw> {
    let this = site.this(cx);
    if this.is_undefined() || this.is_null() {
        return Err(error::type_error(cx, "cannot convert to object"));
    }
    let argument = site.arg(cx, 0);
    let symbol = protocol.symbol(&cx.realm.symbols);
    let key = WellKnown::key(symbol);
    if let Some(object) = argument.as_object() {
        if global {
            check_global_flag(cx, object)?;
        }
        if !global {
            let heap = &*cx.heap;
            let prototype = cx.realm.intrinsic(Intrinsic::RegExpPrototype);
            let header = heap.header(object);
            if header.kind == ObjectKind::RegExp
                && Some(header.shape)
                    == cx.realm.regexp_instance_shape.get().map(|(shape, _)| shape)
                && heap.prototype_of(object) == Some(prototype)
                && let Some(cache) = cx.realm.regexp_flags.get()
                && heap.shape_of(prototype) == cache.shape
            {
                let (_, slot, intrinsic_method) = cache.symbol_slots[protocol as usize];
                let proto_slots = heap.slots_slice(prototype);
                let method = proto_slots[slot as usize];
                if method == Value::object(intrinsic_method)
                    && let Some(this_str) = this.as_string()
                {
                    match protocol {
                        RegExpProtocol::Match if cache.proto_is_pristine(proto_slots) => {
                            let compiled = heap.regexps.program(header.payload);
                            if compiled.group_names().is_none() {
                                let flags = compiled.flags();
                                return symbol_match_pristine(cx, object, this_str, flags);
                            }
                        }
                        RegExpProtocol::Search if cache.proto_exec_is_pristine(proto_slots) => {
                            return symbol_search_pristine(cx, object, this_str);
                        }
                        _ => {}
                    }
                }
                if ops::is_callable(cx.heap, method) {
                    root(cx, method);
                    return crate::vm::call(cx, method, argument, &[this]);
                }
            }
        }
        if let Some(method) = internal::get_method(cx, argument, key)? {
            root(cx, method);
            return crate::vm::call(cx, method, argument, &[this]);
        }
    }
    let string = to_string_id(cx, this)?;
    root(cx, Value::string(string));
    // RegExpCreate(argument, flags): the pattern by ToString, no IsRegExp.
    let pattern = if argument.is_undefined() {
        Value::string(cx.realm.names.empty)
    } else {
        Value::string(to_string_id(cx, argument)?)
    };
    root(cx, pattern);
    let constructor = Value::object(cx.realm.intrinsic(Intrinsic::RegExp));
    let regexp = if global {
        let flags = Value::string(
            cx.heap
                .intern("g")
                .map_err(|error| error::heap_error(cx, error))?,
        );
        crate::vm::construct(cx, constructor, &[pattern, flags], constructor)?
    } else {
        crate::vm::construct(cx, constructor, &[pattern], constructor)?
    };
    root(cx, regexp);
    internal::invoke(cx, regexp, key, &[Value::string(string)])
}

/// A regular expression (`IsRegExp`) must have a `flags` with `g`
/// (`replaceAll` and `matchAll`, step 2.b).
pub(crate) fn check_global_flag(cx: &mut Cx<'_>, object: ObjectId) -> Result<(), Throw> {
    if !is_regexp(cx, Value::object(object))? {
        return Ok(());
    }
    let flags = internal::get_property(cx, object, Names::key(cx.realm.names.flags))?;
    if flags.is_undefined() || flags.is_null() {
        return Err(error::type_error(cx, "cannot convert to object"));
    }
    let flags = to_string_id(cx, flags)?;
    if !units(cx, flags).contains(&u16::from(b'g')) {
        return Err(error::type_error(cx, "regexp must have the 'g' flag"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Runtime, RuntimeConfig};

    #[test]
    fn regexp_flag_cache_roots_cached_objects_and_prototype_shape_across_gc() {
        let mut runtime = Runtime::with_config(RuntimeConfig::default()).unwrap();
        let prototype = runtime.realm().intrinsic(Intrinsic::RegExpPrototype);
        assert!(!runtime.heap.is_dictionary(prototype));
        let cache = *runtime
            .realm()
            .regexp_flags
            .get()
            .expect("RegExpFlagCache installed");
        assert_eq!(cache.shape, runtime.heap.shape_of(prototype));
        assert_eq!(runtime.heap.regexp_shapes[2], Some(cache.shape));

        let mut cached_ids = Vec::with_capacity(15);
        for &(slot, id) in &cache.pristine_slots {
            cached_ids.push(id);
            runtime.heap.set_slot(prototype, slot, Value::UNDEFINED);
        }
        for &(_, slot, id) in &cache.symbol_slots {
            cached_ids.push(id);
            runtime.heap.set_slot(prototype, slot, Value::NULL);
        }

        // Force RegExp.prototype off its original shape (transition + delete -> dictionary).
        let extra_key = runtime.heap.property_key("temp_gc_probe").unwrap();
        runtime
            .heap
            .add_property(
                prototype,
                extra_key,
                PropertyFlags::data(true, true, true),
                Value::int32(1),
            )
            .unwrap();
        assert_ne!(runtime.heap.shape_of(prototype), cache.shape);
        let _ = runtime.heap.delete_property(prototype, extra_key).unwrap();
        assert!(runtime.heap.is_dictionary(prototype));
        assert_ne!(runtime.heap.shape_of(prototype), cache.shape);

        // Collect twice (clearing even gc-stress quarantine) and verify heap invariants.
        runtime.heap.collect();
        runtime.heap.collect();
        runtime.heap.verify();

        // Both the cached prototype ShapeId and all 15 cached intrinsic ObjectIds must stay live.
        assert!(
            runtime.heap.shapes.is_live(cache.shape.0),
            "cached RegExp.prototype ShapeId must remain rooted across GC"
        );
        for &id in &cached_ids {
            assert!(
                runtime.heap.is_live(Value::object(id)),
                "cached intrinsic ObjectId {id:?} must remain rooted across GC"
            );
        }

        // Fresh function and shape allocations must never collide with any cached ID.
        let mark = runtime.heap.roots().mark();
        for i in 0..64u32 {
            let func = runtime.heap.alloc_function(None, None).unwrap();
            runtime.heap.roots().push(Value::object(func));
            assert!(
                !cached_ids.contains(&func),
                "newly allocated JS function collided with cached intrinsic ObjectId {func:?}"
            );
            let obj = runtime
                .heap
                .alloc_object(ObjectKind::Ordinary, None, 0)
                .unwrap();
            runtime.heap.roots().push(Value::object(obj));
            let key = runtime.heap.property_key(&format!("probe_{i}")).unwrap();
            runtime
                .heap
                .add_property(
                    obj,
                    key,
                    PropertyFlags::data(true, true, true),
                    Value::int32(i as i32),
                )
                .unwrap();
            assert_ne!(
                runtime.heap.shape_of(obj),
                cache.shape,
                "newly allocated ShapeId collided with cached RegExp.prototype ShapeId"
            );
        }
        runtime.heap.roots().truncate(mark);
        runtime.heap.collect();
        runtime.heap.verify();
    }

    #[test]
    fn regexp_flag_cache_disables_raw_slot_shortcuts_for_dictionary_prototype() {
        let mut runtime = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let prototype = runtime.realm().intrinsic(Intrinsic::RegExpPrototype);
        assert!(runtime.heap.is_dictionary(prototype));
        let cache = *runtime
            .realm()
            .regexp_flags
            .get()
            .expect("RegExpFlagCache installed");
        assert_eq!(
            cache.shape,
            crate::value::ShapeId(crate::heap::object::NONE)
        );
        assert_eq!(runtime.heap.regexp_shapes[2], None);
        assert_ne!(runtime.heap.shape_of(prototype), cache.shape);
        runtime.heap.collect();
        runtime.heap.collect();
        runtime.heap.verify();
    }
}
