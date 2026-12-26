ENTRY(_start)
SECTIONS {
  . = 0x40000000;
  .text : { *(.text.start) *(.text*) }
  .rodata : { *(.rodata*) }
  .data : ALIGN(16) { *(.data*) *(.sdata*) *(.got*) }
  .init_array : ALIGN(8) { *(.init_array*) }
  .bss : ALIGN(4096) { *(.bss*) *(COMMON) }
  . = ALIGN(16);
  heap_start = .;
  . = 0x40f00000;
  stack_top = .;
  /DISCARD/ : { *(.eh_frame*) *(.note*) *(.comment*) }
}
