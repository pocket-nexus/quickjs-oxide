use oxide_core::heap::arena::Arena;
use oxide_core::heap::gc::Room;
use oxide_core::heap::string::{StringRecord, StringRepr};

fn replace_marked_string() -> (Arena<StringRecord>, u32) {
    let mut arena = Arena::new();
    let mut room = Room::unbounded();
    let old = arena.alloc(StringRecord::new(StringRepr::from_text("old")), &mut room);
    assert!(arena.mark(old));
    assert_eq!(arena.free(old).repr().to_rust_string(), "old");

    let new = arena.alloc(StringRecord::new(StringRepr::from_text("new")), &mut room);
    assert_eq!(new, old);
    (arena, new)
}

#[test]
fn sweep_reclaims_unmarked_replacement() {
    let (mut arena, new) = replace_marked_string();
    let mut reclaimed = Vec::new();
    let freed = arena.sweep(|index, record| {
        reclaimed.push((index, record.repr().to_rust_string()));
    });

    assert_eq!(reclaimed, [(new, String::from("new"))]);
    assert_eq!(freed, 1);
    assert!(!arena.is_live(new));
}

#[test]
fn first_mark_of_replacement_is_fresh() {
    let (mut arena, new) = replace_marked_string();
    assert!(arena.mark(new), "the replacement has never been marked");
    assert!(!arena.mark(new));
    assert_eq!(arena.sweep(|_, _| panic!("swept a marked string")), 0);
    assert_eq!(arena.get(new).repr().to_rust_string(), "new");
}
