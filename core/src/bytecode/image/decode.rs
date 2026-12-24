use alloc::{boxed::Box, rc::Rc, vec::Vec};

use super::{
    Constant, ENGINE_FINGERPRINT, HEADER_SIZE, ImageError, ImageUnit, LoadError, MAGIC, NONE,
    Reader, Text, VERSION, text_ref, wire, wire_atom,
};
use crate::bytecode::{
    Capture, CodeStore, CodeUnit, CodeUnitId, Format, Handler, Insn, Instructions, Opcode,
    PositionTableError, SourcePosition, SourcePositionsBuilder, UnitMetadata, ValidateError,
    ValidateErrorKind, flags,
};
use crate::heap::atom::KEY_INDEX_LIMIT;
use crate::vm::compile::Compiler;
use crate::{
    BytecodeTemplate, HeapError, Intrinsic, KeyKind, ObjectId, PropertyKey, Runtime, StringId,
    Value,
};

/// A verified image of one classic script. Decoding requires neither a
/// runtime nor a source compiler. Installation interns literals and keys in
/// the destination realm and returns the script function, without running it.
pub struct ScriptImage<'a> {
    text: Vec<Text<'a>>,
    key_count: usize,
    code: CodeStore,
    pools: Vec<Vec<Constant>>,
}

impl<'a> ScriptImage<'a> {
    pub fn decode(bytes: &'a [u8]) -> Result<Self, ImageError> {
        Self::decode_from(bytes, Stream::Compact, Text::Latin1)
    }

    fn decode_from(
        bytes: &'a [u8],
        mut stream: Stream,
        latin1: fn(&'a [u8]) -> Text<'a>,
    ) -> Result<Self, ImageError> {
        let mut reader = Reader(bytes);
        if reader.take(4)? != stream.magic() {
            return Err(ImageError::Format);
        }
        let version = reader.u16()?;
        if version != VERSION {
            return Err(ImageError::Version(version));
        }
        if reader.u16()? != HEADER_SIZE {
            return Err(ImageError::Format);
        }
        let length = reader.u32()? as usize;
        if reader.u64()? != ENGINE_FINGERPRINT {
            return Err(ImageError::Fingerprint);
        }
        let checksum = reader.u64()?;
        if reader.0.len() != length {
            return Err(ImageError::Malformed);
        }
        if stream.checksum(reader.0) != checksum {
            return Err(ImageError::Checksum);
        }

        let filename = reader.text()?;
        let filename = (!filename.is_empty()).then(|| Rc::<str>::from(filename));
        let key_count = reader.u32()? as usize;
        let text = reader.list(5, |reader| match reader.u8()? {
            0 => Ok(latin1(reader.blob()?)),
            1 => {
                let count = reader.count(2)?;
                Ok(Text::Utf16(reader.take(count * 2)?))
            }
            _ => Err(ImageError::Malformed),
        })?;
        if key_count > text.len() {
            return Err(ImageError::Malformed);
        }
        if text.len() > KEY_INDEX_LIMIT as usize {
            return Err(ImageError::TooLarge);
        }

        // A tree in postorder. Every old unit is consumed by exactly one
        // parent, so instantiation visits each unit once and cannot cycle.
        let count = reader.count(64)?;
        // Validate against a private store with file-local IDs. Its allocation
        // becomes the runtime's store on a fresh load.
        let mut code = CodeStore {
            units: reserved(count).map_err(|_| ImageError::Allocation)?,
        };
        let mut pools = reserved(count).map_err(|_| ImageError::Allocation)?;
        let mut has_parent = reserved(count).map_err(|_| ImageError::Allocation)?;
        let mut positions_builder = SourcePositionsBuilder::new();
        for index in 0..count {
            let unit = read_unit(
                &mut reader,
                &mut stream,
                &mut positions_builder,
                key_count,
                text.len(),
                filename.clone(),
            )?;
            let root = index + 1 == count;
            if unit.code.has(flags::SCRIPT) != root
                || unit.code.has(flags::MODULE | flags::EVAL)
                || (root
                    && unit
                        .code
                        .captures
                        .iter()
                        .any(|capture| *capture != Capture::None))
            {
                return Err(ImageError::Malformed);
            }
            for child in &unit.code.children {
                let used = has_parent
                    .get_mut(child.index() as usize)
                    .ok_or(ImageError::Malformed)?;
                if core::mem::replace(used, true) {
                    return Err(ImageError::Malformed);
                }
            }
            check_operands(&unit)?;
            code.publish(unit.code).map_err(ImageError::InvalidCode)?;
            pools.push(unit.constants);
            has_parent.push(false);
        }
        if !reader.0.is_empty()
            || !stream.exhausted()
            || count == 0
            || has_parent[..count - 1].contains(&false)
        {
            return Err(ImageError::Malformed);
        }
        Ok(Self {
            text,
            key_count,
            code,
            pools,
        })
    }

    /// Install the verified script. Run the unrooted result or hold it before
    /// allocating again. A failed load publishes no units or cache sites.
    pub fn instantiate(mut self, runtime: &mut Runtime) -> Result<ObjectId, HeapError> {
        let base = runtime.code.len();
        let count = self.code.len();
        if base
            .checked_add(count)
            .is_none_or(|end| end > crate::bytecode::DYNAMIC as usize)
        {
            return Err(HeapError::OutOfMemory);
        }

        // Use Hold, not Pin, while allocation can still fail. Every new atom
        // and constant is reachable during staging. None becomes permanent
        // if the heap refuses even the final bytecode or cache allocation.
        let defer_caches = runtime.realm.lazy_image_caches;
        let mut compiler = runtime.transient_compiler();
        let mark = compiler.heap_mut().roots().mark();
        let result = self.stage(&mut compiler, base as u32, defer_caches);
        compiler.heap_mut().roots().truncate(mark);
        drop(compiler);
        runtime.heap.finish_installation();
        let (function, atoms) = result?;

        // Only static IDs are referenced. No safepoint or guest call may
        // intervene between releasing the temporary roots and publication.
        if base != 0 {
            runtime
                .code
                .units
                .try_reserve(count)
                .map_err(|_| HeapError::OutOfMemory)?;
        }
        for &key in &atoms[..self.key_count] {
            runtime.heap.pin_atom(key);
        }
        link_keys(&mut self.code, atoms, self.key_count);
        if !defer_caches {
            for stored in &self.code.units {
                runtime.heap.ics.reserve(&stored.unit, false);
            }
        }
        if base == 0 {
            runtime.code = self.code;
        } else {
            runtime.code.units.append(&mut self.code.units);
        }
        Ok(function)
    }

    fn stage(
        &mut self,
        compiler: &mut Compiler<'_>,
        base: u32,
        defer_caches: bool,
    ) -> Result<(ObjectId, Vec<StringId>), HeapError> {
        let mut wide = Vec::new();
        let mut atoms = reserved(self.text.len())?;
        for (index, text) in core::mem::take(&mut self.text).into_iter().enumerate() {
            let is_key = index < self.key_count;
            let heap = compiler.heap_mut();
            let atom = match text {
                Text::Latin1(bytes) if is_key => heap.intern_latin1(bytes)?,
                Text::Latin1(bytes) => {
                    let mut copy = reserved(bytes.len())?;
                    copy.extend_from_slice(bytes);
                    heap.alloc_string_repr(crate::heap::string::StringRepr::OneByte(copy.into()))?
                }
                #[cfg(feature = "static-code")]
                Text::StaticLatin1(bytes) => {
                    use crate::heap::string::{Latin1, StringRepr};
                    let repr = StringRepr::OneByte(Latin1::Static(bytes));
                    if is_key {
                        heap.intern_repr(repr)?
                    } else {
                        heap.alloc_string_repr(repr)?
                    }
                }
                Text::Utf16(bytes) => {
                    wide.clear();
                    wide.try_reserve(bytes.len() / 2)
                        .map_err(|_| HeapError::OutOfMemory)?;
                    wide.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .copied()
                            .map(u16::from_le_bytes),
                    );
                    if is_key {
                        heap.intern_units(&wide)?
                    } else {
                        heap.alloc_string_units(&wide)?
                    }
                }
            };
            if !is_key {
                heap.roots().push(Value::string(atom));
            }
            atoms.push(atom);
        }
        drop(wide);

        // The allocator wants a root-first tree with explicit child indexes.
        // Reverse postorder gives the records that order. The corresponding
        // code-store IDs, by contrast, are assigned in publication order.
        let last = (self.code.len() - 1) as u32;
        let mut values = reserved(self.pools.iter().map(Vec::len).sum())?;
        let mut children = reserved(last as usize)?;
        let mut sites = 0usize;
        let pools = core::mem::take(&mut self.pools);
        for (unit, pool) in self.code.units.iter_mut().zip(pools).rev() {
            let code = &mut unit.unit;
            install_constants(compiler, &atoms, pool, &mut values)?;
            code.name_atom = code.name_atom.map(|id| atoms[id.0 as usize]);
            for child in &mut code.children {
                children.push(last - child.index());
                *child = CodeUnitId(base + child.index());
            }
            sites += code.ic_count as usize;
        }

        let mut templates = reserved(self.code.len())?;
        let mut constants = values.as_slice();
        let mut links = children.as_slice();
        for (index, stored) in self.code.units.iter().enumerate().rev() {
            let unit = &stored.unit;
            let (table, rest) = constants.split_at(unit.constant_count as usize);
            let (child, others) = links.split_at(unit.children.len());
            templates.push(BytecodeTemplate {
                unit: CodeUnitId(base + index as u32),
                constants: table,
                children: child,
            });
            constants = rest;
            links = others;
        }
        let prototype = compiler.intrinsic(Intrinsic::FunctionPrototype);
        let heap = compiler.heap_mut();
        // The compiler holds the keys, the text loop roots other strings
        // and install_constants roots BigInts and template objects. Avoid
        // growing the root stack by another copy of the entire pool.
        let function = heap.alloc_bytecode_function_rooted(Some(prototype), None, &templates)?;
        drop(templates);
        drop(values);
        drop(children);
        heap.reserve_image_pins(&atoms[..self.key_count])?;
        if !defer_caches {
            // Appending all sites is the upper bound, even when a collection
            // makes previously used entries available.
            let end = heap
                .ics
                .len()
                .checked_add(sites)
                .ok_or(HeapError::OutOfMemory)?;
            heap.prepare_image_caches(end, &[Value::object(function)])?;
        }
        Ok((function, atoms))
    }
}

fn reserved<T>(count: usize) -> Result<Vec<T>, HeapError> {
    let mut v = Vec::new();
    v.try_reserve_exact(count)
        .map_err(|_| HeapError::OutOfMemory)?;
    Ok(v)
}

impl Runtime {
    /// Load a classic script without executing it. This runtime need not have
    /// a compile host. Run the result with [`Runtime::run_script`] or keep
    /// it across allocations using [`Runtime::hold`].
    pub fn load_image(&mut self, bytes: &[u8]) -> Result<ObjectId, LoadError> {
        ScriptImage::decode(bytes)?
            .instantiate(self)
            .map_err(LoadError::Heap)
    }

    /// Load a typed firmware image. Keys and cache state belong to this
    /// runtime. Instruction bytes are shared with every other consumer.
    #[cfg(feature = "static-code")]
    pub fn load_static_image(&mut self, image: super::StaticImage) -> Result<ObjectId, LoadError> {
        image.decode()?.instantiate(self).map_err(LoadError::Heap)
    }
}

#[cfg(feature = "static-code")]
impl super::StaticImage {
    /// Validate the metadata, all instruction slices and every key index
    /// without allocating a copy of the instructions.
    pub fn decode(self) -> Result<ScriptImage<'static>, ImageError> {
        ScriptImage::decode_from(
            self.metadata,
            Stream::Static(self.instructions),
            Text::StaticLatin1,
        )
    }
}

fn link_keys(code: &mut CodeStore, atoms: Vec<StringId>, key_count: usize) {
    // A single image uses one instruction representation throughout.
    // Keep only the key prefix. Unpinned literal IDs must not escape.
    #[cfg(feature = "static-code")]
    if code.units[0].unit.code.borrowed().is_some() {
        let mut keys = atoms;
        keys.truncate(key_count);
        keys.shrink_to_fit();
        let keys = Rc::new(keys);
        for stored in &mut code.units {
            stored.unit.code.link(&keys);
        }
        return;
    }
    let keys = &atoms[..key_count];
    for stored in &mut code.units {
        for insn in &mut stored.unit.code {
            if has_key(insn.op)
                && let KeyKind::String(id) = insn.key().kind()
            {
                insn.imm = PropertyKey::atom(keys[id.0 as usize]).raw();
            }
        }
    }
}

enum Stream {
    Compact,
    #[cfg(feature = "static-code")]
    Static(&'static [Insn]),
}

impl Stream {
    fn magic(&self) -> &'static [u8; 4] {
        match self {
            Self::Compact => MAGIC,
            #[cfg(feature = "static-code")]
            Self::Static(_) => super::STATIC_MAGIC,
        }
    }

    fn checksum(&self, body: &[u8]) -> u64 {
        match self {
            Self::Compact => wire::checksum(body),
            #[cfg(feature = "static-code")]
            Self::Static(code) => wire::static_checksum(body, code),
        }
    }

    fn exhausted(&self) -> bool {
        match self {
            Self::Compact => true,
            #[cfg(feature = "static-code")]
            Self::Static(code) => code.is_empty(),
        }
    }

    fn read(
        &mut self,
        reader: &mut Reader<'_>,
        strings: usize,
    ) -> Result<Instructions, ImageError> {
        #[cfg(feature = "static-code")]
        if let Self::Static(stream) = self {
            let count = reader.u32()? as usize;
            let (code, rest) = stream
                .split_at_checked(count)
                .ok_or(ImageError::Malformed)?;
            *stream = rest;
            return Instructions::unlinked(code, strings).map_err(ImageError::InvalidCode);
        }
        let code = reader.list(5, |reader| {
            let bytes = reader.take(5)?;
            let op = *Opcode::ALL
                .get(bytes[0] as usize)
                .ok_or(ImageError::Malformed)?;
            let imm = reader.var_u32_from(bytes[4])?;
            if has_key(op) {
                match PropertyKey::from_raw(imm).kind() {
                    KeyKind::Index(_) => {}
                    KeyKind::String(id) => {
                        text_ref(id.0, strings)?;
                    }
                    KeyKind::Symbol(_) => return Err(ImageError::Malformed),
                }
            }
            Ok(Insn::new(op, bytes[1], bytes[2], bytes[3], imm))
        })?;
        Ok(code.into())
    }
}

#[inline]
fn has_key(op: Opcode) -> bool {
    const KEYS: [bool; Opcode::ALL.len()] = {
        let mut keys = [false; Opcode::ALL.len()];
        let mut i = 0;
        while i < keys.len() {
            keys[i] = matches!(
                Opcode::ALL[i].format(),
                Format::Key | Format::AKey | Format::ABKey
            );
            i += 1;
        }
        keys
    };
    KEYS[op as usize]
}

fn read_unit(
    reader: &mut Reader<'_>,
    stream: &mut Stream,
    positions_builder: &mut SourcePositionsBuilder,
    keys: usize,
    strings: usize,
    filename: Option<Rc<str>>,
) -> Result<ImageUnit, ImageError> {
    let register_count = reader.u16()?;
    let parameter_count = reader.u16()?;
    let local_count = reader.u16()?;
    let flags = reader.u16()?;
    let this_slots = reader.u16()?;
    let spill_register = reader.u16()?;
    let spill_slots = reader.u16()?;
    let length = reader.u16()?;
    let ic_count = reader.u32()?;
    let name_atom = match reader.u32()? {
        NONE => None,
        index => Some(wire_atom(text_ref(index, keys)?)),
    };
    let name = Box::from(reader.text()?);
    let line = reader.u32()?;
    let column = reader.u32()?;
    let source = reader.blob()?;
    let source = (!source.is_empty()).then(|| Box::from(source));

    let code = stream.read(reader, keys)?;
    if ic_count as usize > code.len() || flags & !((flags::EVAL << 1) - 1) != 0 {
        return Err(ImageError::Malformed);
    }
    let handlers = reader.list(14, |reader| {
        Ok(Handler {
            start: reader.u32()?,
            end: reader.u32()?,
            target: reader.u32()?,
            register: reader.u16()?,
        })
    })?;
    let children = reader.list(4, |reader| Ok(CodeUnitId(reader.u32()?)))?;
    let captures = reader.list(3, |reader| {
        let tag = reader.u8()?;
        let index = reader.u16()?;
        match tag {
            0 if index == 0 => Ok(Capture::None),
            1 => Ok(Capture::Register(index)),
            2 => Ok(Capture::Outer(index)),
            3 => Ok(Capture::Slot(index)),
            _ => Err(ImageError::Malformed),
        }
    })?;
    let map_position_error = |error| match error {
        PositionTableError::NotStrictlyIncreasing => ImageError::InvalidCode(ValidateError {
            at: None,
            kind: ValidateErrorKind::LineTable,
        }),
        PositionTableError::TooLarge => ImageError::TooLarge,
        PositionTableError::OutOfMemory => ImageError::Allocation,
    };
    let pos_count = reader.count(3)?;
    positions_builder.clear();
    let (mut pc, mut next_line, mut next_column) = (0u32, line, column);
    for _ in 0..pos_count {
        pc = pc
            .checked_add(reader.var_u32()?)
            .ok_or(ImageError::Malformed)?;
        next_line = next_line.wrapping_add(reader.signed_delta()?);
        next_column = next_column.wrapping_add(reader.signed_delta()?);
        positions_builder
            .try_push(SourcePosition {
                pc,
                line: next_line,
                column: next_column,
            })
            .map_err(map_position_error)?;
    }
    let positions = positions_builder.try_finish().map_err(map_position_error)?;
    let direct_eval_sites = reader.list(4, Reader::u32)?;
    if !direct_eval_sites.is_sorted()
        || direct_eval_sites
            .last()
            .is_some_and(|&pc| pc as usize >= code.len())
    {
        return Err(ImageError::Malformed);
    }
    let constants = reader.list(1, |reader| read_constant(reader, strings))?;
    let unit = CodeUnit {
        code,
        register_count,
        parameter_count,
        local_count,
        flags,
        this_slots,
        constant_count: constants.len() as u32,
        spill_register,
        spill_slots,
        // Eager installation replaces the pending offset before publishing.
        ic_base: if ic_count == 0 { 0 } else { u32::MAX }.into(),
        ic_count,
        children: children.into(),
        captures: captures.into(),
        debug_name: name,
        name_atom,
        length,
        metadata: UnitMetadata {
            handlers: handlers.into(),
            filename,
            positions,
            definition: (line != 0 || column != 0).then_some((line, column)),
            source,
            direct_eval_sites: direct_eval_sites.into(),
            atoms: Box::new([]),
        }
        .into_optional(),
    };
    Ok(ImageUnit {
        code: unit,
        constants,
    })
}

// Additional contracts of the source lowering. The generic publication
// validator checks register windows, jumps, handlers and table bounds but
// does not inspect literal types or the cache-site numbering.
fn check_operands(image: &ImageUnit) -> Result<(), ImageError> {
    use crate::vm::ic::{FIELD_NO_SITE, GLOBAL_NO_SITE, IcKind};
    let unit = &image.code;
    if unit.register_count <= unit.parameter_count
        || (unit.has(flags::NEW_TARGET) && unit.local_count == 0)
        || (unit.has(flags::DERIVED) && !unit.has(flags::CONSTRUCTOR))
        || (unit.has(flags::SCRIPT)
            && (unit.parameter_count != 0
                || unit.has(flags::GENERATOR | flags::ASYNC | flags::CONSTRUCTOR)))
        || (unit.spill_register == crate::bytecode::NO_SPILL && unit.spill_slots != 0)
        || unit
            .direct_eval_sites()
            .iter()
            .any(|&pc| unit.code[pc as usize].op != Opcode::Call)
    {
        return Err(ImageError::Malformed);
    }
    // A site can be shared only at the two reserved, uncached sentinels.
    // A cache hit trusts the key and operation selected on its first fill.
    let mut fields = 0u32;
    let mut globals = 0u32;
    let mut constructs = 0u32;
    for insn in unit.code.iter() {
        match insn.op {
            Opcode::NewRegExp => {
                if !matches!(
                    image.constants.get(insn.imm as usize..),
                    Some([Constant::String(_), Constant::String(_), ..])
                ) {
                    return Err(ImageError::Malformed);
                }
            }
            Opcode::LoadCaptured | Opcode::StoreCaptured
                if matches!(unit.captures.get(insn.imm as usize), Some(Capture::None)) =>
            {
                return Err(ImageError::Malformed);
            }
            Opcode::NewObject | Opcode::NewObjectLit if insn.imm as usize > unit.code.len() => {
                return Err(ImageError::Malformed);
            }
            _ => {}
        }
        match IcKind::of(insn.op) {
            Some(IcKind::Get | IcKind::Set | IcKind::Literal) => {
                if u32::from(insn.c) != fields.min(u32::from(FIELD_NO_SITE)) {
                    return Err(ImageError::Malformed);
                }
                fields += 1;
            }
            Some(IcKind::Global) => globals += 1,
            Some(IcKind::Construct) => constructs += 1,
            None => {}
        }
    }
    let mut global = fields.min(u32::from(FIELD_NO_SITE) + 1);
    let mut construct = (global + globals).min(GLOBAL_NO_SITE + 1);
    if construct + constructs != unit.ic_count {
        return Err(ImageError::Malformed);
    }
    if globals != 0 || constructs != 0 {
        for insn in unit.code.iter() {
            match IcKind::of(insn.op) {
                Some(IcKind::Global) => {
                    if insn.site() != Some(global.min(GLOBAL_NO_SITE)) {
                        return Err(ImageError::Malformed);
                    }
                    global += 1;
                }
                Some(IcKind::Construct) => {
                    if insn.imm != construct {
                        return Err(ImageError::Malformed);
                    }
                    construct += 1;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn read_constant(reader: &mut Reader<'_>, strings: usize) -> Result<Constant, ImageError> {
    Ok(Constant::Scalar(match reader.u8()? {
        0 => Value::UNDEFINED,
        1 => Value::NULL,
        2 => Value::FALSE,
        3 => Value::TRUE,
        4 => Value::EMPTY,
        5 => Value::int32(reader.u32()? as i32),
        6 => Value::number(f64::from_bits(reader.u64()?)),
        7 => return Ok(Constant::String(text_ref(reader.u32()?, strings)?)),
        8 => {
            let sign = reader.u8()?;
            let limbs = reader.list(8, Reader::u64)?;
            if sign > 1 || (sign == 1 && limbs.is_empty()) || limbs.last() == Some(&0) {
                return Err(ImageError::Malformed);
            }
            return Ok(Constant::BigInt {
                negative: sign == 1,
                limbs: limbs.into(),
            });
        }
        9 => {
            let entries = reader.list(8, |reader| {
                let cooked = reader.u32()?;
                if cooked != NONE {
                    text_ref(cooked, strings)?;
                }
                let raw = text_ref(reader.u32()?, strings)?;
                Ok((cooked, raw))
            })?;
            return Ok(Constant::Template(entries.into()));
        }
        _ => return Err(ImageError::Malformed),
    }))
}

fn install_constants(
    compiler: &mut Compiler<'_>,
    atoms: &[StringId],
    constants: Vec<Constant>,
    values: &mut Vec<Value>,
) -> Result<(), HeapError> {
    let string = |index: u32| Value::string(atoms[index as usize]);
    for constant in constants {
        let value = match constant {
            Constant::Scalar(value) => value,
            Constant::String(index) => string(index),
            Constant::BigInt { negative, limbs } => {
                Value::bigint(compiler.heap_mut().alloc_bigint(negative, &limbs)?)
            }
            Constant::Template(entries) => {
                let cooked: Vec<_> = entries
                    .iter()
                    .map(|&(index, _)| {
                        if index == NONE {
                            Value::UNDEFINED
                        } else {
                            string(index)
                        }
                    })
                    .collect();
                let raw: Vec<_> = entries.iter().map(|&(_, index)| string(index)).collect();
                Value::object(compiler.template_object(&cooked, &raw)?)
            }
        };
        if value.as_bigint().is_some() || value.as_object().is_some() {
            compiler.heap_mut().roots().push(value);
        }
        values.push(value);
    }
    Ok(())
}
