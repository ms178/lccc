.section .bss
.globl abs_src
.align 32
.type abs_src, @object
.size abs_src, 32768
abs_src:
    .zero 32768
.globl abs_dst
.align 32
.type abs_dst, @object
.size abs_dst, 32768
abs_dst:
    .zero 32768
.globl sel_cond
.align 16
.type sel_cond, @object
.size sel_cond, 32768
sel_cond:
    .zero 32768
.globl sel_true
.align 16
.type sel_true, @object
.size sel_true, 32768
sel_true:
    .zero 32768
.globl sel_false
.align 16
.type sel_false, @object
.size sel_false, 32768
sel_false:
    .zero 32768
.globl sel_dst
.align 16
.type sel_dst, @object
.size sel_dst, 32768
sel_dst:
    .zero 32768
.globl ch_a
.align 16
.type ch_a, @object
.size ch_a, 16384
ch_a:
    .zero 16384
.globl ch_b
.align 16
.type ch_b, @object
.size ch_b, 16384
ch_b:
    .zero 16384
.globl ch_x
.align 16
.type ch_x, @object
.size ch_x, 16384
ch_x:
    .zero 16384
.globl ch_y
.align 16
.type ch_y, @object
.size ch_y, 16384
ch_y:
    .zero 16384
.globl ch_z
.align 16
.type ch_z, @object
.size ch_z, 16384
ch_z:
    .zero 16384
.globl ch_dst
.align 16
.type ch_dst, @object
.size ch_dst, 16384
ch_dst:
    .zero 16384
.globl old_cond
.align 32
.type old_cond, @object
.size old_cond, 32768
old_cond:
    .zero 32768
.globl old_value
.align 16
.type old_value, @object
.size old_value, 32768
old_value:
    .zero 32768
.globl old_dst
.align 16
.type old_dst, @object
.size old_dst, 32768
old_dst:
    .zero 32768
.globl cond_c
.align 32
.type cond_c, @object
.size cond_c, 262144
cond_c:
    .zero 262144
.globl value_c
.align 16
.type value_c, @object
.size value_c, 262144
value_c:
    .zero 262144
.globl dst_c
.align 16
.type dst_c, @object
.size dst_c, 262144
dst_c:
    .zero 262144
.globl cond_dyn
.align 32
.type cond_dyn, @object
.size cond_dyn, 16384
cond_dyn:
    .zero 16384
.globl value_dyn
.align 16
.type value_dyn, @object
.size value_dyn, 16384
value_dyn:
    .zero 16384
.globl dst_dyn
.align 16
.type dst_dyn, @object
.size dst_dyn, 16384
dst_dyn:
    .zero 16384

.text
.globl bench_abs_ternary
.p2align 4
.type bench_abs_ternary, @function
bench_abs_ternary:
.cfi_startproc
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    leaq abs_src(%rip), %rdi
    vbroadcastss .LCFP_0(%rip), %ymm15
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm14
    leaq abs_dst(%rip), %rsi
    xorl %edx, %edx
.p2align 5,,15
.p2align 4
.LBB1:
    vmovups (%rdi,%rdx), %ymm2
    vxorps %ymm15, %ymm2, %ymm3
    vcmpps $1, %ymm2, %ymm14, %ymm4
    vblendvps %ymm4, %ymm2, %ymm3, %ymm5
    vmovups %ymm5, (%rsi,%rdx)
    addq $32, %rdx
    cmpq $32768, %rdx
    jl .LBB1
    vzeroupper
.LBB2:
    ret
.cfi_endproc
.size bench_abs_ternary, .-bench_abs_ternary

.globl bench_select_of_load
.p2align 4
.type bench_select_of_load, @function
bench_select_of_load:
.cfi_startproc
    pushq %rbx
    .cfi_def_cfa_offset 16
    .cfi_offset %rbx, -16
    pushq %r12
    .cfi_def_cfa_offset 24
    .cfi_offset %r12, -24
    pushq %r13
    .cfi_def_cfa_offset 32
    .cfi_offset %r13, -32
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    movl %r8d, %r11d
    sarl $31, %r11d
    andl $7, %r11d
    leal (%r8, %r11), %eax
    sarl $3, %eax
    movslq %eax, %r11
    shlq $5, %r11
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm15
    movq %rcx, %r10
    movq %rcx, %r12
    subq %rdi, %r12
    subq $4, %r12
    cmpq $25, %r12
    jae .LBB8
.LBB4:
    xorl %r11d, %r11d
.LBB5:
    cmpl %r8d, %r11d
    jge .LBB7
.p2align 4,,10
.p2align 3
.LBB6:
    movslq %r11d, %r10
    leaq 0(,%r10,4), %r13
    vmovss (%rdi, %r10, 4), %xmm2
    leaq (%rsi, %r13), %r12
    leaq (%rdx, %r13), %rbx
    vxorps %xmm0, %xmm0, %xmm0
    vucomiss %xmm2, %xmm0
    cmovaq %r12, %rbx
    vmovss (%rbx), %xmm3
    vmovss %xmm3, (%rcx, %r10, 4)
    addl $1, %r11d
    cmpl %r8d, %r11d
    jl .LBB6
.LBB7:
    popq %r13
    .cfi_def_cfa_offset 24
    popq %r12
    .cfi_def_cfa_offset 16
    popq %rbx
    .cfi_def_cfa_offset 8
    vzeroupper
    ret
.LBB8:
    .cfi_def_cfa_offset 32
    movq %r10, %r13
    subq %rsi, %r13
    subq $4, %r13
    cmpq $25, %r13
    jae .LBB10
.LBB9:
    xorl %r11d, %r11d
    jmp .LBB5
.LBB10:
    subq %rdx, %r10
    subq $4, %r10
    cmpq $25, %r10
    jb .LBB9
.LBB11:
    xorl %r10d, %r10d
    cmpq %r11, %r10
    jge .LBB14
.p2align 5,,15
.p2align 4
.LBB13:
    vmovups (%rdi,%r10), %ymm4
    vcmpps $1, %ymm15, %ymm4, %ymm0
    vmovdqa %ymm0, %ymm1
    vpcmpeqd %ymm14, %ymm14, %ymm14
    vxorps %ymm0, %ymm14, %ymm14
    vmaskmovps (%rsi,%r10), %ymm1, %ymm0
    vmaskmovps (%rdx,%r10), %ymm14, %ymm14
    vblendvps %ymm1, %ymm0, %ymm14, %ymm0
    vmovups %ymm0, (%rcx,%r10)
    addq $32, %r10
    cmpq %r11, %r10
    jl .LBB13
.LBB14:
    shrq $2, %r10
    movslq %r10d, %r11
    jmp .LBB5
.cfi_endproc
.size bench_select_of_load, .-bench_select_of_load

.globl bench_ksel_ch
.p2align 4
.type bench_ksel_ch, @function
bench_ksel_ch:
.cfi_startproc
    pushq %rbx
    .cfi_def_cfa_offset 16
    .cfi_offset %rbx, -16
    pushq %r12
    .cfi_def_cfa_offset 24
    .cfi_offset %r12, -24
    pushq %r13
    .cfi_def_cfa_offset 32
    .cfi_offset %r13, -32
    pushq %r14
    .cfi_def_cfa_offset 40
    .cfi_offset %r14, -40
    pushq %r15
    .cfi_def_cfa_offset 48
    .cfi_offset %r15, -48
    pushq %rbp
    .cfi_def_cfa_offset 56
    .cfi_offset %rbp, -56
    subq $200, %rsp
    .cfi_def_cfa_offset 256
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    movq %rdi, %rbx
    movq %rsi, %r12
    movq %rdx, %r13
    movq %rcx, %r14
    movq %r8, %r15
    movq %r9, %rbp
    movq 256(%rsp), %rax
    cltq
    movq %rax, 192(%rsp)
    movl %eax, %r11d
    sarl $31, %r11d
    andl $7, %r11d
    addl %r11d, %eax
    sarl $3, %eax
    movslq %eax, %r8
    shlq $5, %r8
    vbroadcastss .LCFP_1(%rip), %ymm15
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm14
    movq %rbp, %r9
    movq %r9, %rsi
    subq %rdi, %rsi
    subq $4, %rsi
    cmpq $25, %rsi
    jae .LBB21
.LBB17:
    xorl %edx, %edx
.LBB18:
    cmpl 192(%rsp), %edx
    jge .LBB20
.p2align 4,,10
.p2align 3
.LBB19:
    movslq %edx, %r11
    leaq 0(,%r11,4), %r10
    vmovss (%rbx, %r11, 4), %xmm2
    vmovss (%r12, %r11, 4), %xmm3
    leaq (%r10,%r13), %r8
    leaq (%r14, %r10), %r9
    vucomiss .LCFP_2(%rip), %xmm2
    cmovaq %r8, %r9
    leaq (%r15, %r10), %rsi
    vucomiss %xmm2, %xmm3
    cmovaq %r9, %rsi
    vmovss (%rsi), %xmm4
    vmovss %xmm4, (%rbp, %r11, 4)
    addl $1, %edx
    cmpl 192(%rsp), %edx
    jl .LBB19
.LBB20:
    addq $200, %rsp
    .cfi_def_cfa_offset 56
    popq %rbp
    .cfi_def_cfa_offset 48
    popq %r15
    .cfi_def_cfa_offset 40
    popq %r14
    .cfi_def_cfa_offset 32
    popq %r13
    .cfi_def_cfa_offset 24
    popq %r12
    .cfi_def_cfa_offset 16
    popq %rbx
    .cfi_def_cfa_offset 8
    vzeroupper
    ret
.LBB21:
    .cfi_def_cfa_offset 256
    movq %r9, %r11
    subq %r12, %r11
    subq $4, %r11
    cmpq $25, %r11
    jae .LBB23
.LBB22:
    xorl %edx, %edx
    jmp .LBB18
.LBB23:
    movq %r9, %rdi
    subq %r13, %rdi
    subq $4, %rdi
    cmpq $25, %rdi
    jae .LBB25
.LBB24:
    xorl %edx, %edx
    jmp .LBB18
.LBB25:
    movq %r9, %rdx
    subq %r14, %rdx
    subq $4, %rdx
    cmpq $25, %rdx
    jae .LBB27
.LBB26:
    xorl %edx, %edx
    jmp .LBB18
.LBB27:
    subq %r15, %r9
    subq $4, %r9
    cmpq $25, %r9
    jb .LBB22
.LBB28:
    xorl %r10d, %r10d
    cmpq %r8, %r10
    jge .LBB31
.p2align 5,,15
.p2align 4
.LBB30:
    vmovups (%rbx,%r10), %ymm5
    vmovups (%r12,%r10), %ymm6
    vcmpps $1, %ymm6, %ymm5, %ymm7
    vxorps %ymm15, %ymm7, %ymm0
    vmovdqu %ymm0, 144(%rsp)
    vmovdqa %ymm0, %ymm13
    vmaskmovps (%r15,%r10), %ymm13, %ymm0
    vmovdqu %ymm0, 96(%rsp)
    vcmpps $1, %ymm5, %ymm14, %ymm8
    vxorps %ymm15, %ymm8, %ymm9
    vmovdqa %ymm9, %ymm1
    vpand %ymm9, %ymm7, %ymm0
    vmovdqu %ymm0, 144(%rsp)
    vmovdqa %ymm0, %ymm13
    vmaskmovps (%r14,%r10), %ymm13, %ymm0
    vmovdqu %ymm0, 48(%rsp)
    vpand %ymm8, %ymm7, %ymm0
    vmovdqu %ymm0, 144(%rsp)
    vmovdqa %ymm0, %ymm12
    vmaskmovps (%r10,%r13), %ymm12, %ymm0
    vmovdqu %ymm0, 0(%rsp)
    vmovdqu 48(%rsp), %ymm0
    vmovdqu 0(%rsp), %ymm1
    vblendvps %ymm8, %ymm1, %ymm0, %ymm10
    vmovdqu 96(%rsp), %ymm0
    vblendvps %ymm7, %ymm10, %ymm0, %ymm11
    vmovups %ymm11, (%rbp,%r10)
    addq $32, %r10
    cmpq %r8, %r10
    jl .LBB30
.LBB31:
    shrq $2, %r10
    movslq %r10d, %rdx
    jmp .LBB18
.cfi_endproc
.size bench_ksel_ch, .-bench_ksel_ch

.globl bench_conditional_store
.p2align 4
.type bench_conditional_store, @function
bench_conditional_store:
.cfi_startproc
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    leaq old_dst(%rip), %rdi
    leaq old_cond(%rip), %rsi
    leaq old_value(%rip), %rdx
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm15
    xorl %r8d, %r8d
.p2align 5,,15
.p2align 4
.LBB34:
    vmovups (%rsi,%r8), %ymm2
    vcmpps $1, %ymm2, %ymm15, %ymm1
    vmovups (%rdx,%r8), %ymm0
    vmaskmovps %ymm0, %ymm1, (%rdi,%r8)
    addq $32, %r8
    cmpq $32768, %r8
    jl .LBB34
    vzeroupper
.LBB35:
    ret
.cfi_endproc
.size bench_conditional_store, .-bench_conditional_store

.globl bench_kcond_constant
.p2align 4
.type bench_kcond_constant, @function
bench_kcond_constant:
.cfi_startproc
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    leaq dst_c(%rip), %rdi
    leaq cond_c(%rip), %rsi
    leaq value_c(%rip), %rdx
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm15
    xorl %r8d, %r8d
.p2align 5,,15
.p2align 4
.LBB37:
    vmovups (%rsi,%r8), %ymm2
    vcmpps $1, %ymm2, %ymm15, %ymm1
    vmovups (%rdx,%r8), %ymm0
    vmaskmovps %ymm0, %ymm1, (%rdi,%r8)
    addq $32, %r8
    cmpq $262144, %r8
    jl .LBB37
    vzeroupper
.LBB38:
    ret
.cfi_endproc
.size bench_kcond_constant, .-bench_kcond_constant

.globl bench_kcond_dynamic
.p2align 4
.type bench_kcond_dynamic, @function
bench_kcond_dynamic:
.cfi_startproc
    pushq %rbx
    .cfi_def_cfa_offset 16
    .cfi_offset %rbx, -16
    # LCCC_RET_XMM 0
    # LCCC_RET_XMM_BITS 512
    # LCCC_RET_RDX 0
    # LCCC_RET_RAX 0
    # LCCC_VEX_LEGAL 1
    # LCCC_UPPER 0 0
    movq %rdi, %rbx
    movl %edi, %edi
    sarl $31, %edi
    andl $7, %edi
    leal (%rbx, %rdi), %eax
    sarl $3, %eax
    movslq %eax, %rdx
    shlq $5, %rdx
    leaq dst_dyn(%rip), %r8
    leaq cond_dyn(%rip), %r9
    leaq value_dyn(%rip), %r11
    vxorps %xmm0, %xmm0, %xmm0
    vbroadcastss %xmm0, %ymm15
    xorl %r10d, %r10d
    cmpq %rdx, %r10
    jge .LBB43
.p2align 5,,15
.p2align 4
.LBB41:
    vmovups (%r9,%r10), %ymm2
    vcmpps $1, %ymm2, %ymm15, %ymm0
    vmovdqa %ymm0, %ymm1
    vmaskmovps (%r11,%r10), %ymm1, %ymm0
    vmaskmovps %ymm0, %ymm1, (%r8,%r10)
    addq $32, %r10
    cmpq %rdx, %r10
    jl .LBB41
    jmp .LBB43
.LBB42:
    popq %rbx
    .cfi_def_cfa_offset 8
    vzeroupper
    ret
.LBB43:
    .cfi_def_cfa_offset 16
    leaq cond_dyn(%rip), %rdi
    leaq dst_dyn(%rip), %rsi
    leaq value_dyn(%rip), %rdx
    shrq $2, %r10
    movslq %r10d, %r9
    movslq %ebx, %r11
    cmpq %r11, %r9
    jge .LBB42
.p2align 4,,10
.p2align 3
.LBB45:
    vmovss (%rdi, %r9, 4), %xmm3
    vucomiss .LCFP_2(%rip), %xmm3
    jbe .LBB47
.LBB46:
    vmovss (%rdx, %r9, 4), %xmm4
    vmovss %xmm4, (%rsi, %r9, 4)
.LBB47:
    addq $1, %r9
    cmpq %r11, %r9
    jl .LBB45
    jmp .LBB42
.cfi_endproc
.size bench_kcond_dynamic, .-bench_kcond_dynamic

.section .rodata
.p2align 4
.LCFP_0:
    .quad 2147483648
    .quad 0
.p2align 4
.LCFP_1:
    .quad 4294967295
    .quad 0
.p2align 4
.LCFP_2:
    .quad 0
    .quad 0

.section .note.GNU-stack,"",@progbits
