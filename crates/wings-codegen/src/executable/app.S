#ifdef __APPLE__
#define SYMBOL(name) _##name
.section __TEXT,__const
#else
#define SYMBOL(name) name
.section .note.GNU-stack,"",@progbits
.section .rodata
#endif
.globl SYMBOL(wings_manifest)
SYMBOL(wings_manifest):
.incbin "manifest.json"
.balign 16
.globl SYMBOL(wings_object)
SYMBOL(wings_object):
.incbin "program.o"
