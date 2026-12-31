; Return a pointer to the greeting.
section .rodata
message: db "Hello", 0

section .text
global greet
greet:
    lea rax, [rel message]
    ret
