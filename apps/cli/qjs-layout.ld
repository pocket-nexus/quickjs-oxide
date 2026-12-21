/* Keep the first dispatch jump at its former cache-line offset. With
   compact code units the release loop reaches it 16 bytes earlier.
   Match the section independently of the crate hash in qjs.order. */
SECTIONS {
  .text : ALIGN(64) {
    . += 48;
    *(.text.*10oxide_core2vm6interp6run_at)
    *(.text .text.*)
  }
}
INSERT BEFORE .init;
