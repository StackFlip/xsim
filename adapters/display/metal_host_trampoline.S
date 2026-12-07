/* Tail-jump __DATA,__interpose trampolines for XsimMetalHostSim.dylib.
 * When a call does not target a checked MTLSimDriver Metal simulator service,
 * jump straight to dyld's chained original slot so [%rsp] keeps the untouched
 * caller return address for downstream adapters (XsimIOSurfaceHostSim,
 * XsimHIDHostSim).
 */
    .text

    .globl _xsim_metal_tramp_lookup
    .private_extern _xsim_metal_tramp_lookup
    .p2align 4, 0x90
_xsim_metal_tramp_lookup:
    pushq   %rdi
    pushq   %rsi
    pushq   %rdx
    movq    %rsi, %rdi
    movq    24(%rsp), %rsi
    callq   _xsim_metal_should_intercept_lookup
    testl   %eax, %eax
    popq    %rdx
    popq    %rsi
    popq    %rdi
    jnz     _xsim_metal_bridged_lookup
    jmpq    *_xsim_metal_lookup_interpose+8(%rip)

    .globl _xsim_metal_tramp_create
    .private_extern _xsim_metal_tramp_create
    .p2align 4, 0x90
_xsim_metal_tramp_create:
    pushq   %rdi
    pushq   %rsi
    pushq   %rdx
    movq    %rdx, %rsi
    movq    24(%rsp), %rdx
    callq   _xsim_metal_should_intercept_create
    testl   %eax, %eax
    popq    %rdx
    popq    %rsi
    popq    %rdi
    jnz     _xsim_metal_create_host_service
    jmpq    *_xsim_metal_create_interpose+8(%rip)

    .globl _xsim_metal_tramp_enable
    .private_extern _xsim_metal_tramp_enable
    .p2align 4, 0x90
_xsim_metal_tramp_enable:
    pushq   %rdi
    movq    8(%rsp), %rsi
    callq   _xsim_metal_should_intercept_enable
    testl   %eax, %eax
    popq    %rdi
    jnz     _xsim_metal_enable_host_mode
    jmpq    *_xsim_metal_enable_interpose+8(%rip)
