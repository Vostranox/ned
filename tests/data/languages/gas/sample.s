# Return a pointer to the greeting.
.section .rodata
message:
        .asciz "Hello"

.text
.globl greet
greet:
        leaq message(%rip), %rax
        ret
