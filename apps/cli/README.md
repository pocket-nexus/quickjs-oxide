# qjs command-line application

Owns arguments, files, module-loading policy, diagnostics and process exits. It uses quickjs-oxide with the native adapter. CLI/oracle integration tests and fixed fixtures live under tests.

```sh
cargo test -p quickjs-oxide-cli --test cli
```

See [workspace architecture](../../docs/architecture.md) for dependency and lifetime boundaries.

## Low-memory runs

`qjs --low-memory --memory-report app.js` lowers the GC budget floor to
128 KiB, uses a growth factor of 0.5, and enables compaction at 25% free
slots once 1,024 slots are free. The VM starts with a smaller register
reservation and grows heap storage in smaller steps. The heap cap and
stack limits stay unchanged. Use
`qjs --low-memory --memory-report -q` to inspect the initial realm.

Explicit `--min-heap-kib N`, `--min-heap-mib N`, `--gc-growth F` and
`--compact-frag-pct N` settings override the profile in either order.
Growth must be finite and positive. The percentage is 0–100, with 0
leaving only the automatic compaction triggers. See [heap policy](../../docs/heap.md#the-trigger).

## Diagnostics

`--gc-stats`, `--memory-report` and `--disassemble` work in every build;
`--ic-stats` needs the `ic-stats` feature, `--gc-stress=N` the `gc-stress`
feature, and `--test262` the `test262-host` feature. `qjs --help` lists the
options; [profiling documentation](../../docs/profiling.md) describes the
reports.
