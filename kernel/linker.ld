/* AetherOS kernel: higher-half, top 2 GiB. The loader places the image at any
   physical address and maps it at these virtual addresses with per-segment
   permissions, so only the virtual layout matters here. */
ENTRY(_start)

KERNEL_VMA = 0xffffffff80000000;

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R X */
    rodata PT_LOAD FLAGS(4); /* R   */
    data   PT_LOAD FLAGS(6); /* R W */
}

SECTIONS
{
    . = KERNEL_VMA;
    __kernel_virt_start = .;

    .text : {
        KEEP(*(.text.entry))
        *(.text .text.*)
    } :text

    . = ALIGN(0x1000);
    .rodata : {
        *(.rodata .rodata.*)
        . = ALIGN(8);
        __extable_start = .;
        KEEP(*(.extable))
        __extable_end = .;
        . = ALIGN(8);
        __ktest_start = .;
        KEEP(*(.ktest))
        __ktest_end = .;
    } :rodata

    . = ALIGN(0x1000);
    .data : {
        *(.data .data.*)
        *(.got .got.*)
    } :data

    . = ALIGN(0x1000);
    .bss (NOLOAD) : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    . = ALIGN(0x1000);
    __kernel_virt_end = .;

    /DISCARD/ : {
        *(.comment)
        *(.note .note.*)
        *(.eh_frame .eh_frame.*)
    }
}
