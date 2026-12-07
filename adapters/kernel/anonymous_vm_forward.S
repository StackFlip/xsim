/* Recreate only the checked Darling prologues replaced by adapter jumps.
 * Their remaining original instructions execute at the validated offsets.
 */
.text
.globl _xsim_original_mach_vm_map
.private_extern _xsim_original_mach_vm_map
_xsim_original_mach_vm_map:
    pushq %rbp
    movq %rsp,%rbp
    pushq %r14
    pushq %rbx
    subq $0x60,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_MAP_CONTINUATION_DELTA,%r11
    jmp *%r11
.globl _xsim_original_mach_vm_deallocate
.private_extern _xsim_original_mach_vm_deallocate
_xsim_original_mach_vm_deallocate:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x20,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_DEALLOCATE_CONTINUATION_DELTA,%r11
    jmp *%r11
.globl _xsim_original_sys_fork
.private_extern _xsim_original_sys_fork
_xsim_original_sys_fork:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x30,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_FORK_CONTINUATION_DELTA,%r11
    jmp *%r11
.globl _xsim_original_sys_mmap
.private_extern _xsim_original_sys_mmap
_xsim_original_sys_mmap:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x40,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_MMAP_CONTINUATION_DELTA,%r11
    jmp *%r11
.globl _xsim_original_sys_munmap
.private_extern _xsim_original_sys_munmap
_xsim_original_sys_munmap:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x20,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_MUNMAP_CONTINUATION_DELTA,%r11
    jmp *%r11

.globl _xsim_original_mach_make_memory_entry_64
.private_extern _xsim_original_mach_make_memory_entry_64
_xsim_original_mach_make_memory_entry_64:
    pushq %rbp
    movq %rsp,%rbp
    subq $0xa0,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_MAKE_ENTRY_CONTINUATION_DELTA,%r11
    jmp *%r11

.globl _xsim_original_sys_mprotect
.private_extern _xsim_original_sys_mprotect
_xsim_original_sys_mprotect:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x30,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_MPROTECT_CONTINUATION_DELTA,%r11
    jmp *%r11

.globl _xsim_original_mach_vm_protect
.private_extern _xsim_original_mach_vm_protect
_xsim_original_mach_vm_protect:
    pushq %rbp
    movq %rsp,%rbp
    subq $0x30,%rsp
    movq ___linux_syscall@GOTPCREL(%rip),%r11
    addq $XSIM_VM_PROTECT_CONTINUATION_DELTA,%r11
    jmp *%r11
