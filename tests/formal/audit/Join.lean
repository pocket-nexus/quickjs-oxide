-- Run after PerceusMemory.lean. Output is test data for the Rust unit probe.
open QuickJsOxide.Formal

def main : IO Unit := do
  let states : List OwnState11 := [
    .primitive, .safe, .maybeUnique, .uniqueFrozen, .uniqueParent, .uniqueTree,
    .borrowedParam, .borrowedLocal, .borrowedTree, .clobbered, .poison]
  for tb in [false, true] do
    for a in states do
      for b in states do
        IO.println s!"{tb} {a.code} {b.code} {(joinState11 tb a b).code}"
