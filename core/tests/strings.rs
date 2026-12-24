//! Interning, property keys, symbols and BigInt records.

use oxide_core::{AtomMode, Heap, KeyKind, ObjectKind, PropertyFlags, PropertyKey, Value};

#[test]
fn a_capped_concatenation_admits_the_whole_string_before_a_read() {
    for suffix in ["é", "λ"] {
        let mut heap = Heap::default();
        let prefix = "a".repeat(4096);
        let left = heap.intern_pinned(&prefix).unwrap();
        let right = heap.intern_pinned(suffix).unwrap();
        heap.collect();
        let before = heap.bytes();
        let flat_bytes = (prefix.len() + 1) * if suffix == "é" { 1 } else { 2 };
        heap.gc_mut().limits.max_bytes = before + flat_bytes - 1;
        assert_eq!(
            heap.alloc_rope(left, right),
            Err(oxide_core::HeapError::OutOfMemory)
        );
        assert!(heap.bytes() <= before);
        heap.gc_mut().limits.max_bytes = before + flat_bytes + 4096;
        let result = heap.alloc_rope(left, right).unwrap();
        let charged = heap.bytes() + flat_bytes;
        assert!(charged <= heap.gc().limits.max_bytes);
        assert_eq!(heap.string_text(result), prefix + suffix);
        assert_eq!(heap.bytes(), charged);
        assert_eq!(heap.string_len(result), 4097);
        heap.collect();
        assert!(heap.bytes() <= charged - flat_bytes);
    }
}

#[test]
fn unrelated_growth_cannot_consume_space_for_a_deferred_read() {
    use oxide_core::{HeapError, Runtime, RuntimeOptions};
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    let part = rt.heap_mut().intern_pinned(&"x".repeat(8192)).unwrap();
    rt.run_gc();
    let limit = rt.heap().bytes() + 24 * 1024;
    rt.heap_mut().gc_mut().limits.max_bytes = limit;
    let joined = rt.heap_mut().alloc_rope(part, part).unwrap();
    let root = rt.hold(Value::string(joined));
    let before = rt.memory_report();
    assert_eq!(before.flattening_reserve, 16384);
    assert!(before.reserved_bytes() + before.flattening_reserve <= limit);
    assert!(before.reserved_bytes() + 12000 <= limit);
    assert_eq!(
        rt.heap_mut().alloc_string(&"y".repeat(12000)),
        Err(HeapError::OutOfMemory)
    );
    let after = rt.memory_report();
    assert_eq!(after.flattening_reserve, 0);
    assert_eq!(after.rope_bytes, 16384);
    assert_eq!(rt.heap().string_text(joined), "x".repeat(16384));
    assert!(rt.heap().bytes() <= limit);
    rt.release(root);
    rt.run_gc();
    assert_eq!(rt.memory_report().rope_bytes, 0);
    rt.heap_mut().alloc_string(&"y".repeat(12000)).unwrap();
}

#[test]
fn interning_is_by_content() {
    let mut heap = Heap::default();
    let ascii = heap.intern("length").unwrap();
    assert_eq!(heap.intern("length").unwrap(), ascii);
    let units: Vec<u16> = "length".encode_utf16().collect();
    assert_eq!(heap.intern_units(&units).unwrap(), ascii);

    let latin1 = heap.intern("caf\u{e9}").unwrap();
    assert_eq!(
        heap.intern_units(&[0x63, 0x61, 0x66, 0xE9]).unwrap(),
        latin1
    );
    let greek = heap.intern("\u{3b1}\u{3b2}").unwrap();
    assert_eq!(heap.intern_units(&[0x3B1, 0x3B2]).unwrap(), greek);
    let astral = heap.intern("\u{1F600}").unwrap();
    assert_eq!(heap.intern_units(&[0xD83D, 0xDE00]).unwrap(), astral);
    let lone = heap.intern_units(&[0xD800]).unwrap();
    assert_ne!(lone, astral);
    assert_eq!(heap.atom_table().len(), 5);

    let plain = heap.alloc_string("length").unwrap();
    assert_ne!(plain, ascii);
    assert!(!heap.string(plain).is_atom && heap.string(ascii).is_atom);
    assert_eq!(heap.intern_string(plain).unwrap(), ascii);
    assert_eq!(heap.intern_string(ascii).unwrap(), ascii);
    assert_eq!(heap.atom_table().len(), 5);
    assert_eq!(heap.string_text(greek), "\u{3b1}\u{3b2}");
    assert_eq!(
        heap.property_key("length").unwrap(),
        PropertyKey::atom(ascii)
    );
}

#[test]
fn latin1_entries_agree_with_the_unit_entries() {
    let mut heap = Heap::default();
    let ascii = heap.intern("length").unwrap();
    assert_eq!(heap.intern_latin1(b"length").unwrap(), ascii);
    let latin1 = heap.intern_latin1(&[0x63, 0x61, 0x66, 0xE9]).unwrap();
    assert_eq!(heap.intern("caf\u{e9}").unwrap(), latin1);
    assert_eq!(heap.intern_latin1(b"").unwrap(), heap.intern("").unwrap());
    assert_eq!(heap.atom_table().len(), 3);
    for text in [
        "0",
        "42",
        "2147483647",
        "01",
        "4294967294",
        "4294967295",
        "x",
    ] {
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(
            heap.property_key_latin1(text.as_bytes()).unwrap(),
            heap.property_key_units(&units).unwrap(),
            "{text}"
        );
    }
    // The atoms of the non-index spellings, and no others.
    assert_eq!(heap.atom_table().len(), 7);
}

#[test]
fn index_keys_stay_out_of_the_atom_table() {
    let mut heap = Heap::default();
    for text in ["0", "1", "42", "2147483647"] {
        let key = heap.property_key(text).unwrap();
        assert!(matches!(key.kind(), KeyKind::Index(_)), "{text}");
    }
    assert_eq!(
        heap.property_key("7").unwrap(),
        PropertyKey::index(7).unwrap()
    );
    let units: Vec<u16> = "99".encode_utf16().collect();
    assert_eq!(
        heap.property_key_units(&units).unwrap(),
        PropertyKey::index(99).unwrap()
    );
    assert!(heap.atom_table().is_empty());

    // Not canonical, or too large for an immediate: atoms.
    for text in ["01", "-1", "1.5", "4294967295", "2147483648"] {
        let key = heap.property_key(text).unwrap();
        assert!(matches!(key.kind(), KeyKind::String(_)), "{text}");
    }
    assert_eq!(heap.atom_table().len(), 5);
    let KeyKind::String(large) = heap.property_key("2147483648").unwrap().kind() else {
        unreachable!()
    };
    assert_eq!(
        heap.string(large).array_index,
        1 << 31,
        "large indices still order as indices"
    );
}

#[test]
fn pinned_atoms_survive_collection() {
    // A heap starts in `AtomMode::Pin`.
    let mut heap = Heap::default();
    let atom = heap.intern("survivor").unwrap();
    let plain = heap.alloc_string("transient").unwrap();
    heap.collect();
    assert!(heap.is_live(Value::string(atom)));
    assert!(!heap.is_live(Value::string(plain)));
    assert_eq!(heap.intern("survivor").unwrap(), atom);
    assert_eq!(heap.string_text(atom), "survivor");
}

#[test]
fn weak_atoms_live_as_long_as_their_holders() {
    let mut heap = Heap::default();
    heap.set_atom_mode(AtomMode::Weak);
    let holder = heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
    heap.handles().create(Value::object(holder));
    let kept = heap.property_key("kept").unwrap();
    heap.add_property(holder, kept, PropertyFlags::DEFAULT, Value::TRUE)
        .unwrap();
    let dropped = heap.intern("dropped").unwrap();
    let pinned = heap.intern_pinned("pinned").unwrap();
    heap.collect();
    assert!(!heap.is_live(Value::string(dropped)), "no holder");
    assert!(heap.is_live(Value::string(pinned)));
    assert_eq!(heap.property_key("kept").unwrap(), kept, "a shape holds it");
    let again = heap.intern("dropped").unwrap();
    assert_eq!(heap.string_text(again), "dropped");
    assert_eq!(heap.intern("dropped").unwrap(), again);
    // An atom found again in pin mode is pinned from then on.
    heap.set_atom_mode(AtomMode::Pin);
    assert_eq!(heap.intern("dropped").unwrap(), again);
    heap.set_atom_mode(AtomMode::Weak);
    heap.collect();
    assert!(heap.is_live(Value::string(again)));
}

#[test]
fn symbols_and_bigints_are_traced() {
    let mut heap = Heap::default();
    let holder = heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
    let handle = heap.handles().create(Value::object(holder));
    let description = heap.alloc_string("tag").unwrap();
    heap.set_element(holder, 0, Value::string(description))
        .unwrap();
    let symbol = heap.alloc_symbol(Some(description), false).unwrap();
    heap.set_element(holder, 0, Value::symbol(symbol)).unwrap();
    let big = heap.alloc_bigint(true, &[1, 2, 0, 0]).unwrap();
    heap.set_element(holder, 1, Value::bigint(big)).unwrap();
    let keyed = heap.alloc_symbol(None, false).unwrap();
    let key = PropertyKey::symbol(keyed);
    heap.add_property(holder, key, PropertyFlags::DEFAULT, Value::TRUE)
        .unwrap();
    let orphan = heap.alloc_bigint(false, &[7]).unwrap();
    heap.collect();

    assert!(heap.is_live(Value::symbol(symbol)));
    assert_eq!(
        heap.symbol_description(symbol),
        Some(description),
        "the description is traced"
    );
    assert!(heap.is_live(Value::string(description)));
    assert_eq!(
        &*heap.bigint(big).limbs,
        &[1, 2],
        "trailing zero limbs are trimmed"
    );
    assert!(heap.bigint(big).negative);
    assert!(
        heap.is_live(Value::symbol(keyed)),
        "a key in a shape is traced"
    );
    assert!(!heap.is_live(Value::bigint(orphan)));
    assert_eq!(heap.get_property(holder, key), Some(Value::TRUE));

    heap.handles().release(handle);
    heap.collect();
    for value in [
        Value::symbol(symbol),
        Value::string(description),
        Value::bigint(big),
        Value::symbol(keyed),
    ] {
        assert!(!heap.is_live(value));
    }
    let zero = heap.alloc_bigint(true, &[0]).unwrap();
    assert!(
        !heap.bigint(zero).negative && heap.bigint(zero).limbs.is_empty(),
        "no negative zero"
    );
}

#[test]
fn latin1_utf16_and_string_entries_share_atoms_in_either_order() {
    let mut heap = Heap::default();

    // Units first, then Latin-1, then &str, then non-atom StringId.
    let cafe_units = [0x63u16, 0x61, 0x66, 0xE9];
    let cafe_bytes = [0x63u8, 0x61, 0x66, 0xE9];
    let cafe = heap.intern_units(&cafe_units).unwrap();
    assert_eq!(heap.intern_latin1(&cafe_bytes).unwrap(), cafe);
    assert_eq!(heap.intern("caf\u{e9}").unwrap(), cafe);
    let plain_cafe = heap.alloc_string("caf\u{e9}").unwrap();
    assert_ne!(plain_cafe, cafe);
    assert_eq!(heap.intern_string(plain_cafe).unwrap(), cafe);
    assert_eq!(
        heap.property_key_string(plain_cafe).unwrap(),
        PropertyKey::atom(cafe)
    );

    // Boundary between OneByte (0xFF) and TwoByte (0x0100).
    let max_one_byte = heap.intern_units(&[0x00FF]).unwrap();
    assert_eq!(heap.intern_latin1(&[0xFF]).unwrap(), max_one_byte);
    let min_two_byte = heap.intern_units(&[0x0100]).unwrap();
    assert_ne!(min_two_byte, max_one_byte);
    let plain_two_byte = heap.alloc_string_units(&[0x0100]).unwrap();
    assert_eq!(heap.intern_string(plain_two_byte).unwrap(), min_two_byte);

    // Rope flattened and matched against an existing atom, plus a new rope miss.
    let left = heap.intern("pre").unwrap();
    let right = heap.intern("fix").unwrap();
    let existing = heap.intern("prefix").unwrap();
    let rope_hit = heap.alloc_rope(left, right).unwrap();
    assert_eq!(heap.intern_string(rope_hit).unwrap(), existing);
    assert_eq!(
        heap.property_key_string(rope_hit).unwrap(),
        PropertyKey::atom(existing)
    );

    let rope_miss = heap.alloc_rope(right, left).unwrap();
    let fixpre = heap.intern_string(rope_miss).unwrap();
    assert_ne!(fixpre, rope_miss);
    assert_eq!(heap.intern_latin1(b"fixpre").unwrap(), fixpre);
    assert_eq!(
        heap.intern_units(&[
            b'f' as u16,
            b'i' as u16,
            b'x' as u16,
            b'p' as u16,
            b'r' as u16,
            b'e' as u16
        ])
        .unwrap(),
        fixpre
    );

    // Property keys from strings: immediate index vs large index vs name.
    let zero_plain = heap.alloc_string("0").unwrap();
    assert_eq!(
        heap.property_key_string(zero_plain).unwrap(),
        PropertyKey::index(0).unwrap()
    );
    let large_plain = heap.alloc_string("2147483648").unwrap();
    let KeyKind::String(large_atom) = heap.property_key_string(large_plain).unwrap().kind() else {
        unreachable!();
    };
    assert_eq!(heap.string(large_atom).array_index, 1 << 31);
    assert_eq!(
        heap.property_key_string(large_atom).unwrap(),
        PropertyKey::atom(large_atom)
    );

    // An immediate-index atom is not pinned when converted to a PropertyKey::Index.
    heap.set_atom_mode(AtomMode::Weak);
    let weak_zero_atom = heap.intern("0").unwrap();
    heap.set_atom_mode(AtomMode::Pin);
    assert_eq!(
        heap.property_key_string(weak_zero_atom).unwrap(),
        PropertyKey::index(0).unwrap()
    );
    heap.set_atom_mode(AtomMode::Weak);
    heap.collect();
    assert!(!heap.is_live(Value::string(weak_zero_atom)));
}

#[test]
fn hash_collisions_compare_content_across_entries_and_gc() {
    // Five distinct strings with the same 32-bit FNV-1a content hash (0x5d8b6dab):
    // two 5-unit ASCII strings, one 6-unit Latin-1 string, and two 6-unit TwoByte strings.
    let ascii_a: &[u8] = b"alpha";
    let ascii_a_units: Vec<u16> = ascii_a.iter().map(|&b| u16::from(b)).collect();
    let ascii_b: &[u8] = b"lAQc3";
    let ascii_b_units: Vec<u16> = ascii_b.iter().map(|&b| u16::from(b)).collect();
    let latin1_bytes: &[u8] = &[0xF6, b'o', b'j', b'K', b'H', b'J'];
    let latin1_units: Vec<u16> = latin1_bytes.iter().map(|&b| u16::from(b)).collect();
    let wide_a: &[u16] = &[
        0x03B5,
        b'p' as u16,
        b'E' as u16,
        b'U' as u16,
        b'y' as u16,
        b'l' as u16,
    ];
    let wide_b: &[u16] = &[
        0x040B,
        b'_' as u16,
        b'D' as u16,
        b'k' as u16,
        b'G' as u16,
        b'b' as u16,
    ];

    let mut heap = Heap::default();
    heap.set_atom_mode(AtomMode::Weak);
    let root_mark = heap.roots().mark();

    let id_a = heap.intern_latin1(ascii_a).unwrap();
    heap.roots().push(Value::string(id_a));
    let id_b = heap.intern_units(&ascii_b_units).unwrap();
    heap.roots().push(Value::string(id_b));
    let id_l = heap.intern_units(&latin1_units).unwrap();
    heap.roots().push(Value::string(id_l));
    let id_wa = heap.intern_units(wide_a).unwrap();
    heap.roots().push(Value::string(id_wa));
    let id_wb = heap.intern_units(wide_b).unwrap();
    heap.roots().push(Value::string(id_wb));

    // All five collide in the same bucket yet produce five distinct atoms.
    let all = [id_a, id_b, id_l, id_wa, id_wb];
    for (i, &x) in all.iter().enumerate() {
        for (j, &y) in all.iter().enumerate() {
            if i == j {
                assert_eq!(x, y);
            } else {
                assert_ne!(x, y);
            }
        }
    }
    assert_eq!(heap.atom_table().len(), 5);

    // Every entry point resolves each colliding string to its own atom.
    assert_eq!(heap.intern_units(&ascii_a_units).unwrap(), id_a);
    assert_eq!(heap.intern_latin1(ascii_b).unwrap(), id_b);
    assert_eq!(heap.intern_latin1(latin1_bytes).unwrap(), id_l);
    assert_eq!(heap.intern_units(wide_a).unwrap(), id_wa);
    assert_eq!(heap.intern_units(wide_b).unwrap(), id_wb);

    // Non-atom strings colliding on hash resolve to their matching atoms without duplicating.
    let plain_a = heap.alloc_string_units(&ascii_a_units).unwrap();
    heap.roots().push(Value::string(plain_a));
    let plain_l = heap.alloc_string_units(&latin1_units).unwrap();
    heap.roots().push(Value::string(plain_l));
    let plain_wa = heap.alloc_string_units(wide_a).unwrap();
    heap.roots().push(Value::string(plain_wa));
    let plain_wb = heap.alloc_string_units(wide_b).unwrap();
    heap.roots().push(Value::string(plain_wb));
    assert_eq!(heap.intern_string(plain_a).unwrap(), id_a);
    assert_eq!(heap.intern_string(plain_l).unwrap(), id_l);
    assert_eq!(heap.intern_string(plain_wa).unwrap(), id_wa);
    assert_eq!(heap.intern_string(plain_wb).unwrap(), id_wb);
    assert_eq!(heap.atom_table().len(), 5);

    // Pin two colliding atoms (one OneByte, one TwoByte), sweep the rest, and verify.
    heap.set_atom_mode(AtomMode::Pin);
    assert_eq!(heap.intern_units(&latin1_units).unwrap(), id_l);
    assert_eq!(heap.intern_string(plain_wa).unwrap(), id_wa);
    heap.roots().truncate(root_mark);
    heap.set_atom_mode(AtomMode::Weak);
    heap.collect();

    assert!(!heap.is_live(Value::string(id_a)));
    assert!(!heap.is_live(Value::string(id_b)));
    assert!(heap.is_live(Value::string(id_l)));
    assert!(heap.is_live(Value::string(id_wa)));
    assert!(!heap.is_live(Value::string(id_wb)));
    assert_eq!(heap.atom_table().len(), 2);

    assert_eq!(heap.intern_latin1(latin1_bytes).unwrap(), id_l);
    assert_eq!(heap.intern_units(wide_a).unwrap(), id_wa);
    let new_wb = heap.intern_units(wide_b).unwrap();
    heap.roots().push(Value::string(new_wb));
    assert_ne!(new_wb, id_l);
    assert_ne!(new_wb, id_wa);
    assert_eq!(heap.atom_table().len(), 3);
    heap.verify();
}
