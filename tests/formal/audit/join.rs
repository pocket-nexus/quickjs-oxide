// Appended only to the temporary copy of bytecode/validate.rs.
#[cfg(test)]
#[test]
fn formal_audit_join() {
    let states = [
        STATE_PRIMITIVE,
        STATE_SAFE,
        STATE_MAYBE_UNIQUE,
        STATE_UNIQUE_FROZEN,
        STATE_UNIQUE_PARENT,
        STATE_UNIQUE_TREE,
        STATE_BORROWED_PARAM,
        STATE_BORROWED_LOCAL,
        STATE_BORROWED_TREE,
        STATE_CLOBBERED,
        STATE_POISON,
    ];
    for (code, &state) in states.iter().enumerate() {
        assert_eq!(usize::from(state), code, "state encoding changed");
    }
    let mut rows = include_str!("join.txt").lines();
    for tree in [false, true] {
        for a in states {
            for b in states {
                let expected = rows.next().expect("missing Lean join result");
                let result = join_state(a, b, tree);
                assert_eq!(std::format!("{tree} {a} {b} {result}"), expected);
            }
        }
    }
    assert!(rows.next().is_none(), "unexpected Lean join results");
}
