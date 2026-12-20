# qjs command-line application

Owns arguments, files, module-loading policy, diagnostics and process exits. It uses quickjs-oxide with the native adapter. CLI/oracle integration tests and fixed fixtures live under tests.

```sh
cargo test -p quickjs-oxide-cli --test cli
```

See [workspace architecture](../../docs/architecture.md) for dependency and lifetime boundaries.

## Diagnostics

Use `qjs --compact-growth --memory-report -q` to inspect a smaller initial
heap with the default GC settings. `--low-memory` also sets the budget floor
to 128 KiB and the growth factor to 0.5. Explicit `--min-heap-kib` and
`--gc-growth` settings override the preset. Set `--heap-cap-kib` separately
to limit the [engine heap](../../docs/heap.md#the-memory-cap).

`qjs --low-memory --lazy-builtins --heap-cap-kib 128 -e 'print(Math.abs(-42))'`
uses both the compact preset and [lazy builtin methods](../../docs/heap.md#lazy-builtin-methods).
Each option can be used independently. Reading a method for the first time
can allocate a function.

`--gc-stats`, `--memory-report` and `--disassemble` work in every build;
`--ic-stats` needs the `ic-stats` feature, `--gc-stress=N` the `gc-stress`
feature, and `--test262` the `test262-host` feature. `qjs --help` lists the
options; [profiling documentation](../../docs/profiling.md) describes the
reports.
