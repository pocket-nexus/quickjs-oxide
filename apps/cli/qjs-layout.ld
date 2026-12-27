/* The pinned compiler places the first indirect dispatch jump 301 bytes
   into run_at. Start at 16 mod 64 to keep the jump at 61 mod 64.
   Match the section independently of the crate hash in qjs.order. */
SECTIONS {
  .text : ALIGN(64) {
    . += 16;
    *(.text.*10oxide_core2vm6interp6run_at)
    *(.text .text.*)
  }
}
INSERT BEFORE .init;
