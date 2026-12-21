//! The memory report: what every part of a runtime holds, read from the
//! bitmaps, free lists and capacities without a collection.
//! [`MemoryReport::reserved_bytes`] equals [`Heap::bytes`], the total the heap
//! cap compares against.

use alloc::{borrow::ToOwned, format, string::String, vec::Vec};
use core::fmt;

use super::Heap;
use super::arena::{Arena, Record};
use super::gc::GcStats;
use crate::vm::jobs::Job;

pub(super) fn storage<T>(values: &Vec<T>) -> usize {
    values.capacity() * size_of::<T>()
}

/// One typed arena's records and storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArenaReport {
    /// Live records.
    pub live: usize,
    /// Slots, live or free.
    pub capacity: usize,
    /// Bytes held by live records and their out-of-line payloads.
    pub used_bytes: usize,
    /// Out-of-line storage included in both `used_bytes` and `reserved_bytes`.
    pub extra_bytes: usize,
    /// Bytes reserved: record storage, bitmaps, the free list and payloads.
    pub reserved_bytes: usize,
}

impl ArenaReport {
    fn of<T: Record>(arena: &Arena<T>) -> Self {
        ArenaReport {
            live: arena.live_count(),
            capacity: arena.slot_count(),
            used_bytes: arena.used_bytes(),
            extra_bytes: arena.extra_bytes(),
            reserved_bytes: arena.bytes(),
        }
    }
}

/// The value heap: the ranges of slots that objects' properties and
/// elements live in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValueHeapReport {
    /// Slots held by live ranges.
    pub used_slots: usize,
    /// Free ranges by size class: `free_by_class[k]` counts free ranges of
    /// `class_size(k)` slots.
    pub free_by_class: Vec<usize>,
    /// Free runs the class lists do not hold, and their slots.
    pub free_runs: usize,
    pub free_run_slots: usize,
    /// Slots allocated, used or free.
    pub capacity_slots: usize,
    pub reserved_bytes: usize,
}

/// What the code units and their side tables hold. The static units (the
/// code store) are not on the heap: they are not collected and do not count
/// against the cap. The dynamic units (compiled at run time) are, and
/// `dynamic_bytes` counts toward [`MemoryReport::reserved_bytes`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeReport {
    /// Live units, static and dynamic.
    pub units: usize,
    pub static_units: usize,
    /// Static header capacity (including call plans) and per-unit tables.
    /// Excludes instructions, shared filenames and shared atom mappings.
    pub static_metadata_bytes: usize,
    pub dynamic_units: usize,
    /// Bytes the dynamic units hold ([`CodeUnit::bytes`](crate::CodeUnit::bytes)).
    pub dynamic_bytes: usize,
    /// Dynamic code including its arena, mark bits and pin stack.
    pub dynamic_reserved_bytes: usize,
    pub instructions: usize,
    /// Logical size, including instructions executed from read-only slices.
    pub instruction_bytes: usize,
    /// The subset of `instruction_bytes` borrowed from firmware.
    pub borrowed_instruction_bytes: usize,
    /// Bytes of the units' source-position tables.
    pub position_bytes: usize,
    /// Bytes of source text kept for `Function.prototype.toString`.
    pub source_bytes: usize,
    /// Compiled regular-expression programs, and the bytes they hold.
    pub regexp_programs: usize,
    pub regexp_bytes: usize,
    /// Program arena, mark bits, index and live program storage.
    pub regexp_reserved_bytes: usize,
}

/// A runtime's memory, part by part.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryReport {
    pub objects: ArenaReport,
    pub shapes: ArenaReport,
    pub strings: ArenaReport,
    pub symbols: ArenaReport,
    pub bigints: ArenaReport,
    pub cells: ArenaReport,
    pub functions: ArenaReport,
    pub bytecode: ArenaReport,
    pub internals: ArenaReport,
    pub values: ValueHeapReport,
    /// Bytes of flattened ropes (the strings arena counts a rope as empty).
    pub rope_bytes: usize,
    /// Headroom for flattening under a cap. No storage has been allocated
    /// for it yet, so it is excluded from `reserved_bytes()`.
    pub flattening_reserve: usize,
    /// Interned strings.
    pub atoms: usize,
    /// Distinct hashes the atom table can hold without growing.
    pub atom_capacity: usize,
    /// Storage of the atom table, included in `table_bytes`.
    pub atom_bytes: usize,
    /// Weak shape roots and prototype guard dependencies in `table_bytes`.
    pub shape_table_bytes: usize,
    /// Atoms that live as long as the heap.
    pub pinned_atoms: usize,
    pub code: CodeReport,
    /// Registers the register file has room for.
    pub register_capacity: usize,
    /// Registers made addressable so far: the file never shrinks, so this is
    /// its high-water mark.
    pub register_high_water: usize,
    /// Inline-cache entries, held or free.
    pub ic_entries: usize,
    /// Entries no unit holds, reused by the next units published.
    pub ic_free: usize,
    /// Image sites still waiting for first entry, excluded from `ic_entries`.
    pub ic_deferred: usize,
    /// Reserved cache storage, already included in `table_bytes`.
    pub ic_bytes: usize,
    pub gc: GcStats,
    /// Gross nominal bytes allocated since the last collection.
    pub allocated_since_gc: usize,
    /// Part of the gross total already returned by local reference counting.
    #[cfg(feature = "precise-rc")]
    pub retired_since_gc: usize,
    /// The trigger compares outstanding nominal bytes against this threshold.
    pub threshold: usize,
    /// The reserved-bytes budget the last collection set.
    pub budget: usize,
    /// Storage for ropes, atoms, array hole markers, shape roots, prototypes and inline caches.
    pub table_bytes: usize,
    /// Collector worklists, weak-key tracing and recorded pauses, outside the cap.
    pub gc_workspace_bytes: usize,
    /// Register file and VM stack storage, outside the cap.
    pub vm_stack_bytes: usize,
    /// Root vectors, handle tables and pending jobs, outside the cap.
    pub roots_and_jobs_bytes: usize,
    /// The heap cap in bytes; `usize::MAX` for none.
    pub cap: usize,
}

impl MemoryReport {
    /// The arenas by name, in report order.
    pub fn arenas(&self) -> [(&'static str, &ArenaReport); 9] {
        [
            ("objects", &self.objects),
            ("shapes", &self.shapes),
            ("strings", &self.strings),
            ("symbols", &self.symbols),
            ("bigints", &self.bigints),
            ("cells", &self.cells),
            ("functions", &self.functions),
            ("bytecode", &self.bytecode),
            ("internals", &self.internals),
        ]
    }

    /// Bytes reserved on the heap: what the cap compares against.
    pub fn reserved_bytes(&self) -> usize {
        self.arenas()
            .iter()
            .map(|(_, arena)| arena.reserved_bytes)
            .sum::<usize>()
            + self.values.reserved_bytes
            + self.rope_bytes
            + self.code.dynamic_reserved_bytes
            + self.code.regexp_reserved_bytes
            + self.table_bytes
    }
}

impl Heap {
    pub(crate) fn report(&self) -> MemoryReport {
        let allocated_since_gc = self.gc.allocated;
        #[cfg(feature = "precise-rc")]
        let allocated_since_gc = allocated_since_gc.saturating_add(self.gc.retired);
        let mut free_by_class = Vec::new();
        for range in self.values.free_blocks() {
            let class = super::values::class_of(range.len) as usize;
            if free_by_class.len() <= class {
                free_by_class.resize(class + 1, 0);
            }
            free_by_class[class] += 1;
        }
        MemoryReport {
            objects: ArenaReport::of(&self.objects),
            shapes: ArenaReport::of(&self.shapes),
            strings: ArenaReport::of(&self.strings),
            symbols: ArenaReport::of(&self.symbols),
            bigints: ArenaReport::of(&self.bigints),
            cells: ArenaReport::of(&self.cells),
            functions: ArenaReport::of(&self.payloads.functions),
            bytecode: ArenaReport::of(&self.payloads.bytecode),
            internals: ArenaReport::of(&self.payloads.internals),
            values: ValueHeapReport {
                used_slots: self.values.used_slots(),
                free_by_class,
                free_runs: self.values.free_runs().count(),
                free_run_slots: self
                    .values
                    .free_runs()
                    .map(|(start, end)| (end - start) as usize)
                    .sum(),
                capacity_slots: self.values.used_slots() + self.values.free_slots(),
                reserved_bytes: self.values.bytes(),
            },
            rope_bytes: self.rope_bytes.get(),
            flattening_reserve: if self.gc.limits.max_bytes == usize::MAX {
                0
            } else {
                self.flattening_reserve()
            },
            atoms: self.atoms.len(),
            atom_capacity: self.atoms.capacity(),
            atom_bytes: self.atoms.bytes(),
            shape_table_bytes: self.shape_roots.allocation_size() + self.prototype_bytes(),
            pinned_atoms: self.pinned_prefix as usize + self.pinned_atoms.len(),
            code: CodeReport {
                dynamic_units: self.code.len(),
                dynamic_bytes: self.code.live_bytes(),
                dynamic_reserved_bytes: self.code.reserved_bytes(),
                regexp_programs: self.regexps.len(),
                regexp_bytes: self.regexps.bytes(),
                regexp_reserved_bytes: self.regexps.reserved_bytes(),
                ..CodeReport::default()
            },
            register_capacity: self.vm.registers.capacity(),
            register_high_water: self.vm.registers.len(),
            ic_entries: self.ics.len(),
            ic_free: self.ics.free_len(),
            ic_deferred: 0,
            ic_bytes: self.ics.bytes(),
            gc: self.gc.stats,
            allocated_since_gc,
            #[cfg(feature = "precise-rc")]
            retired_since_gc: self.gc.retired,
            threshold: self.gc.threshold(),
            budget: self.gc.budget(),
            table_bytes: self.table_bytes(),
            gc_workspace_bytes: self.gc.workspace_bytes(),
            vm_stack_bytes: storage(&self.vm.registers)
                + storage(&self.vm.natives)
                + storage(&self.vm.frames)
                + storage(&self.vm.active)
                + self
                    .vm
                    .unpositioned
                    .as_ref()
                    .map_or(0, |(_, sites)| storage(sites))
                + size_of_val(&*self.vm.via)
                + storage(&self.vm.via.calls)
                + storage(&self.vm.via.frames),
            roots_and_jobs_bytes: self.roots.storage_bytes()
                + storage(&self.kept)
                + storage(&self.rejections)
                + storage(&self.modules)
                + storage(&self.pinned_atoms)
                + storage(&self.held_atoms)
                + self.jobs.capacity() * size_of::<Job>()
                + self
                    .jobs
                    .iter()
                    .map(|job| match job {
                        Job::Call { args, .. } => storage(args),
                        _ => 0,
                    })
                    .sum::<usize>(),
            cap: self.gc.limits.max_bytes,
        }
    }
}

fn kib(bytes: usize) -> String {
    format!("{:.1} KiB", bytes as f64 / 1024.0)
}

impl fmt::Display for MemoryReport {
    /// `qjs --memory-report`'s table.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{:<12}{:>10}{:>10}{:>14}{:>14}",
            "memory", "live", "capacity", "used", "reserved"
        )?;
        for (name, arena) in self.arenas() {
            writeln!(
                f,
                "{name:<12}{:>10}{:>10}{:>14}{:>14}",
                arena.live,
                arena.capacity,
                kib(arena.used_bytes),
                kib(arena.reserved_bytes)
            )?;
        }
        let free: usize = self.values.capacity_slots - self.values.used_slots;
        writeln!(
            f,
            "{:<12}{:>10}{:>10}{:>14}{:>14}",
            "values",
            self.values.used_slots,
            self.values.capacity_slots,
            kib(self.values.used_slots * 8),
            kib(self.values.reserved_bytes)
        )?;
        writeln!(
            f,
            "  free value slots: {free} in {:?} by class and {} runs of {} slots",
            self.values.free_by_class, self.values.free_runs, self.values.free_run_slots
        )?;
        writeln!(
            f,
            "ropes: {}; atoms: {} ({} pinned); tables {}",
            kib(self.rope_bytes),
            self.atoms,
            self.pinned_atoms,
            kib(self.table_bytes)
        )?;
        if self.flattening_reserve != 0 {
            writeln!(
                f,
                "  headroom for deferred string contents {}",
                kib(self.flattening_reserve)
            )?;
        }
        writeln!(
            f,
            "  atom table {} hashes, {}, shape tables {}, out of line {} shapes, {} internals",
            self.atom_capacity,
            kib(self.atom_bytes),
            kib(self.shape_table_bytes),
            kib(self.shapes.extra_bytes),
            kib(self.internals.extra_bytes)
        )?;
        writeln!(
            f,
            "heap reserved: {}; threshold {}; budget {}; cap {}",
            kib(self.reserved_bytes()),
            kib(self.threshold),
            kib(self.budget),
            if self.cap == usize::MAX {
                "none".to_owned()
            } else {
                kib(self.cap)
            }
        )?;
        writeln!(
            f,
            "outside heap cap: GC workspace {}, VM stack {}, roots and jobs {}",
            kib(self.gc_workspace_bytes),
            kib(self.vm_stack_bytes),
            kib(self.roots_and_jobs_bytes)
        )?;
        writeln!(
            f,
            "code: {} units ({} static, {} dynamic holding {}), {} instructions ({}), \
             positions {}, source {}, {} regexp programs ({})",
            self.code.units,
            self.code.static_units,
            self.code.dynamic_units,
            kib(self.code.dynamic_bytes),
            self.code.instructions,
            kib(self.code.instruction_bytes),
            kib(self.code.position_bytes),
            kib(self.code.source_bytes),
            self.code.regexp_programs,
            kib(self.code.regexp_bytes)
        )?;
        writeln!(
            f,
            "  static metadata {}, borrowed instructions {}",
            kib(self.code.static_metadata_bytes),
            kib(self.code.borrowed_instruction_bytes)
        )?;
        writeln!(
            f,
            "  reserved for dynamic code {}, regexp programs {}",
            kib(self.code.dynamic_reserved_bytes),
            kib(self.code.regexp_reserved_bytes)
        )?;
        writeln!(
            f,
            "registers: {} high-water, {} capacity; inline caches: {} entries, {} free, {} deferred, {} reserved",
            self.register_high_water,
            self.register_capacity,
            self.ic_entries,
            self.ic_free,
            self.ic_deferred,
            kib(self.ic_bytes)
        )?;
        writeln!(
            f,
            "gc: {} collections, {} records and {} freed, live {}",
            self.gc.collections,
            self.gc.freed_records,
            kib(self.gc.freed_bytes as usize),
            kib(self.gc.live_bytes)
        )
    }
}
