// Reuse a marked record's slot while a marked neighbor stays live.
#[kani::proof]
#[kani::unwind(8)]
fn reused_slot_mark_epoch() {
    #[derive(Debug, PartialEq)]
    struct Entry(u32);
    impl Record for Entry {
        fn vacant() -> Self { Entry(0) }
    }
    let mut arena = Arena::new();
    let mut room = Room::unbounded();
    let old: u32 = kani::any();
    let new: u32 = kani::any();
    let mark_replacement: bool = kani::any();
    let i = arena.alloc(Entry(old), &mut room);
    let neighbor = arena.alloc(Entry(0), &mut room);
    assert!(arena.mark(i));
    assert!(arena.mark(neighbor));
    assert_eq!(arena.free(i).0, old);
    assert!(!arena.is_marked(i));
    assert_eq!(arena.alloc(Entry(new), &mut room), i);
    assert!(!arena.is_marked(i));
    if mark_replacement {
        assert!(arena.mark(i));
        assert!(!arena.mark(i));
    }
    let mut called = false;
    let freed = arena.sweep(|id, entry| {
        assert!(!called && id == i && entry.0 == new);
        called = true;
    });
    assert_eq!(called, !mark_replacement);
    assert_eq!(freed, usize::from(!mark_replacement));
    assert_eq!(arena.is_live(i), mark_replacement);
    assert!(arena.is_live(neighbor));
}
