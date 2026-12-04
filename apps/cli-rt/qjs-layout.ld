/* qjs-rt.order places vm::interp::run_at first. Keep its entry at 16 mod 64,
   matching qjs-layout.ld so metadata size does not shift the interpreter's
   branch alignment within its cache line. */
SECTIONS {
  .text : ALIGN(64) {
    . += 16;
    *(.text .text.*)
  }
}
INSERT BEFORE .init;
