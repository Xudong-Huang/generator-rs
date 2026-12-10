.text
.globl _prefetch
.align 2
_prefetch:
    prfm pldl1keep, [x0]
    ret

.text
.globl _bootstrap_green_task
.align 2
_bootstrap_green_task:
    mov x0, x19  // arg0
    mov x1, x20  // arg1
    mov x30, #0  // clear LR
    ret x21
