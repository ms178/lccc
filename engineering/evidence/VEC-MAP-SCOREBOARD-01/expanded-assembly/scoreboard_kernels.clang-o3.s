	.att_syntax
	.file	"scoreboard_kernels.c"
	.section	.rodata.cst4,"aM",@progbits,4
	.p2align	2, 0x0                          # -- Begin function bench_abs_ternary
.LCPI0_0:
	.long	0x80000000                      # float -0
	.text
	.globl	bench_abs_ternary
	.prefalign	4, .Lfunc_end0, nop
	.type	bench_abs_ternary,@function
bench_abs_ternary:                      # @bench_abs_ternary
	.cfi_startproc
# %bb.0:
	xorl	%eax, %eax
	leaq	abs_src(%rip), %rcx
	vbroadcastss	.LCPI0_0(%rip), %ymm0   # ymm0 = [-0.0E+0,-0.0E+0,-0.0E+0,-0.0E+0,-0.0E+0,-0.0E+0,-0.0E+0,-0.0E+0]
	leaq	abs_dst(%rip), %rdx
	.p2align	4
.LBB0_1:                                # =>This Inner Loop Header: Depth=1
	vmovups	(%rcx,%rax,4), %ymm1
	vmovups	32(%rcx,%rax,4), %ymm2
	vmovups	64(%rcx,%rax,4), %ymm3
	vmovups	96(%rcx,%rax,4), %ymm4
	vxorps	%ymm0, %ymm1, %ymm5
	vxorps	%ymm0, %ymm2, %ymm6
	vxorps	%ymm0, %ymm3, %ymm7
	vxorps	%ymm0, %ymm4, %ymm8
	vmaxps	%ymm5, %ymm1, %ymm1
	vmaxps	%ymm6, %ymm2, %ymm2
	vmaxps	%ymm7, %ymm3, %ymm3
	vmaxps	%ymm8, %ymm4, %ymm4
	vmovups	%ymm1, (%rdx,%rax,4)
	vmovups	%ymm2, 32(%rdx,%rax,4)
	vmovups	%ymm3, 64(%rdx,%rax,4)
	vmovups	%ymm4, 96(%rdx,%rax,4)
	addq	$32, %rax
	cmpq	$8192, %rax                     # imm = 0x2000
	jne	.LBB0_1
# %bb.2:
	vzeroupper
	retq
.Lfunc_end0:
	.size	bench_abs_ternary, .Lfunc_end0-bench_abs_ternary
	.cfi_endproc
                                        # -- End function
	.globl	bench_select_of_load            # -- Begin function bench_select_of_load
	.prefalign	4, .Lfunc_end1, nop
	.type	bench_select_of_load,@function
bench_select_of_load:                   # @bench_select_of_load
	.cfi_startproc
# %bb.0:
	movl	%r8d, %eax
	testl	%r8d, %r8d
	jle	.LBB1_28
# %bb.1:
	pushq	%rbp
	.cfi_def_cfa_offset 16
	pushq	%r15
	.cfi_def_cfa_offset 24
	pushq	%r14
	.cfi_def_cfa_offset 32
	pushq	%r13
	.cfi_def_cfa_offset 40
	pushq	%r12
	.cfi_def_cfa_offset 48
	pushq	%rbx
	.cfi_def_cfa_offset 56
	.cfi_offset %rbx, -56
	.cfi_offset %r12, -48
	.cfi_offset %r13, -40
	.cfi_offset %r14, -32
	.cfi_offset %r15, -24
	.cfi_offset %rbp, -16
	movq	%rdx, %r8
	movq	%rsi, %rdx
	movl	%eax, %r10d
	cmpl	$16, %eax
	jb	.LBB1_2
# %bb.3:
	movq	%rdi, %rax
	subq	%rcx, %rax
	cmpq	$-31, %rax
	setae	%al
	movq	%rdx, %rsi
	subq	%rcx, %rsi
	cmpq	$-31, %rsi
	setae	%sil
	orb	%al, %sil
	movq	%r8, %rax
	subq	%rcx, %rax
	cmpq	$-31, %rax
	setae	%al
	orb	%sil, %al
	je	.LBB1_5
.LBB1_2:
	xorl	%esi, %esi
.LBB1_24:
	movq	%rsi, %r9
	testb	$1, %r10b
	je	.LBB1_26
# %bb.25:
	vxorps	%xmm0, %xmm0, %xmm0
	vucomiss	(%rdi,%rsi,4), %xmm0
	movq	%r8, %rax
	cmovaq	%rdx, %rax
	vmovss	(%rax,%rsi,4), %xmm0            # xmm0 = mem[0],zero,zero,zero
	vmovss	%xmm0, (%rcx,%rsi,4)
	leaq	1(%rsi), %r9
.LBB1_26:
	leaq	-1(%r10), %rax
	cmpq	%rax, %rsi
	je	.LBB1_27
# %bb.29:
	vxorps	%xmm0, %xmm0, %xmm0
	jmp	.LBB1_31
	.p2align	4
.LBB1_30:                               #   in Loop: Header=BB1_31 Depth=1
	vmovss	4(%rax,%r9,4), %xmm1            # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, 4(%rcx,%r9,4)
	addq	$2, %r9
	cmpq	%r9, %r10
	je	.LBB1_27
.LBB1_31:                               # =>This Inner Loop Header: Depth=1
	vucomiss	(%rdi,%r9,4), %xmm0
	movq	%rdx, %rax
	ja	.LBB1_33
# %bb.32:                               #   in Loop: Header=BB1_31 Depth=1
	movq	%r8, %rax
.LBB1_33:                               #   in Loop: Header=BB1_31 Depth=1
	vmovss	(%rax,%r9,4), %xmm1             # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%rcx,%r9,4)
	vucomiss	4(%rdi,%r9,4), %xmm0
	movq	%rdx, %rax
	ja	.LBB1_30
# %bb.34:                               #   in Loop: Header=BB1_31 Depth=1
	movq	%r8, %rax
	jmp	.LBB1_30
.LBB1_5:
	movl	%r10d, %eax
	andl	$2147483640, %eax               # imm = 0x7FFFFFF8
	movq	%rax, -16(%rsp)                 # 8-byte Spill
	movq	%r10, -8(%rsp)                  # 8-byte Spill
	movl	%r10d, %r9d
	shrl	$3, %r9d
	andl	$268435455, %r9d                # imm = 0xFFFFFFF
	shlq	$5, %r9
	xorl	%r10d, %r10d
	vxorps	%xmm0, %xmm0, %xmm0
	jmp	.LBB1_7
	.p2align	4
.LBB1_6:                                #   in Loop: Header=BB1_7 Depth=1
	vmovss	(%rax,%r10), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vinsertps	$16, 4(%r14,%r10), %xmm1, %xmm1 # xmm1 = xmm1[0],mem[0],xmm1[2,3]
	vinsertps	$32, 8(%r15,%r10), %xmm1, %xmm1 # xmm1 = xmm1[0,1],mem[0],xmm1[3]
	vinsertps	$48, 12(%r12,%r10), %xmm1, %xmm1 # xmm1 = xmm1[0,1,2],mem[0]
	vmovss	16(%r13,%r10), %xmm2            # xmm2 = mem[0],zero,zero,zero
	vinsertps	$16, 20(%rbp,%r10), %xmm2, %xmm2 # xmm2 = xmm2[0],mem[0],xmm2[2,3]
	vinsertps	$32, 24(%rsi,%r10), %xmm2, %xmm2 # xmm2 = xmm2[0,1],mem[0],xmm2[3]
	vinsertps	$48, 28(%r11,%r10), %xmm2, %xmm2 # xmm2 = xmm2[0,1,2],mem[0]
	vmovups	%xmm2, 16(%rcx,%r10)
	vmovups	%xmm1, (%rcx,%r10)
	addq	$32, %r10
	cmpq	%r10, %r9
	je	.LBB1_23
.LBB1_7:                                # =>This Inner Loop Header: Depth=1
	vmovups	(%rdi,%r10), %ymm1
	vcmpltps	%ymm0, %ymm1, %ymm1
	vmovmskps	%ymm1, %ebx
	movq	%rdx, %rax
	testb	$1, %bl
	jne	.LBB1_8
# %bb.15:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %rax
	movq	%rdx, %r14
	testb	$2, %bl
	je	.LBB1_16
.LBB1_9:                                #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %r15
	testb	$4, %bl
	jne	.LBB1_10
.LBB1_17:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %r15
	movq	%rdx, %r12
	testb	$8, %bl
	je	.LBB1_18
.LBB1_11:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %r13
	testb	$16, %bl
	jne	.LBB1_12
.LBB1_19:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %r13
	movq	%rdx, %rbp
	testb	$32, %bl
	je	.LBB1_20
.LBB1_13:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %rsi
	testb	$64, %bl
	jne	.LBB1_14
.LBB1_21:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %rsi
	movq	%rdx, %r11
	testb	$-128, %bl
	jne	.LBB1_6
	jmp	.LBB1_22
	.p2align	4
.LBB1_8:                                #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %r14
	testb	$2, %bl
	jne	.LBB1_9
.LBB1_16:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %r14
	movq	%rdx, %r15
	testb	$4, %bl
	je	.LBB1_17
.LBB1_10:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %r12
	testb	$8, %bl
	jne	.LBB1_11
.LBB1_18:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %r12
	movq	%rdx, %r13
	testb	$16, %bl
	je	.LBB1_19
.LBB1_12:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %rbp
	testb	$32, %bl
	jne	.LBB1_13
.LBB1_20:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %rbp
	movq	%rdx, %rsi
	testb	$64, %bl
	je	.LBB1_21
.LBB1_14:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%rdx, %r11
	testb	$-128, %bl
	jne	.LBB1_6
.LBB1_22:                               #   in Loop: Header=BB1_7 Depth=1
	movq	%r8, %r11
	jmp	.LBB1_6
.LBB1_23:
	movq	-8(%rsp), %r10                  # 8-byte Reload
	movq	-16(%rsp), %rsi                 # 8-byte Reload
	cmpl	%r10d, %esi
	jne	.LBB1_24
.LBB1_27:
	popq	%rbx
	.cfi_def_cfa_offset 48
	popq	%r12
	.cfi_def_cfa_offset 40
	popq	%r13
	.cfi_def_cfa_offset 32
	popq	%r14
	.cfi_def_cfa_offset 24
	popq	%r15
	.cfi_def_cfa_offset 16
	popq	%rbp
	.cfi_def_cfa_offset 8
	.cfi_restore %rbx
	.cfi_restore %r12
	.cfi_restore %r13
	.cfi_restore %r14
	.cfi_restore %r15
	.cfi_restore %rbp
.LBB1_28:
	vzeroupper
	retq
.Lfunc_end1:
	.size	bench_select_of_load, .Lfunc_end1-bench_select_of_load
	.cfi_endproc
                                        # -- End function
	.globl	bench_ksel_ch                   # -- Begin function bench_ksel_ch
	.prefalign	4, .Lfunc_end2, nop
	.type	bench_ksel_ch,@function
bench_ksel_ch:                          # @bench_ksel_ch
	.cfi_startproc
# %bb.0:
	pushq	%rbx
	.cfi_def_cfa_offset 16
	.cfi_offset %rbx, -16
	movl	16(%rsp), %eax
	testl	%eax, %eax
	jle	.LBB2_5
# %bb.1:
	cmpl	$1, %eax
	jne	.LBB2_6
# %bb.2:
	xorl	%eax, %eax
	jmp	.LBB2_4
.LBB2_6:
	movl	%eax, %r10d
	movl	%r10d, %r11d
	andl	$2147483646, %r11d              # imm = 0x7FFFFFFE
	xorl	%eax, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	jmp	.LBB2_7
	.p2align	4
.LBB2_11:                               #   in Loop: Header=BB2_7 Depth=1
	vmovss	4(%rsi,%rax,4), %xmm2           # xmm2 = mem[0],zero,zero,zero
	vucomiss	%xmm1, %xmm2
	cmovbeq	%r8, %rbx
	vmovss	4(%rbx,%rax,4), %xmm1           # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, 4(%r9,%rax,4)
	addq	$2, %rax
	cmpq	%rax, %r11
	je	.LBB2_3
.LBB2_7:                                # =>This Inner Loop Header: Depth=1
	vmovss	(%rdi,%rax,4), %xmm1            # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	movq	%rdx, %rbx
	ja	.LBB2_9
# %bb.8:                                #   in Loop: Header=BB2_7 Depth=1
	movq	%rcx, %rbx
.LBB2_9:                                #   in Loop: Header=BB2_7 Depth=1
	vmovss	(%rsi,%rax,4), %xmm2            # xmm2 = mem[0],zero,zero,zero
	vucomiss	%xmm1, %xmm2
	cmovbeq	%r8, %rbx
	vmovss	(%rbx,%rax,4), %xmm1            # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%r9,%rax,4)
	vmovss	4(%rdi,%rax,4), %xmm1           # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	movq	%rdx, %rbx
	ja	.LBB2_11
# %bb.10:                               #   in Loop: Header=BB2_7 Depth=1
	movq	%rcx, %rbx
	jmp	.LBB2_11
.LBB2_3:
	testb	$1, %r10b
	je	.LBB2_5
.LBB2_4:
	vmovss	(%rdi,%rax,4), %xmm0            # xmm0 = mem[0],zero,zero,zero
	vxorps	%xmm1, %xmm1, %xmm1
	vucomiss	%xmm1, %xmm0
	cmovaq	%rdx, %rcx
	vmovss	(%rsi,%rax,4), %xmm1            # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	cmovaq	%rcx, %r8
	vmovss	(%r8,%rax,4), %xmm0             # xmm0 = mem[0],zero,zero,zero
	vmovss	%xmm0, (%r9,%rax,4)
.LBB2_5:
	popq	%rbx
	.cfi_def_cfa_offset 8
	retq
.Lfunc_end2:
	.size	bench_ksel_ch, .Lfunc_end2-bench_ksel_ch
	.cfi_endproc
                                        # -- End function
	.globl	bench_conditional_store         # -- Begin function bench_conditional_store
	.prefalign	4, .Lfunc_end3, nop
	.type	bench_conditional_store,@function
bench_conditional_store:                # @bench_conditional_store
	.cfi_startproc
# %bb.0:
	xorl	%eax, %eax
	leaq	old_cond(%rip), %rcx
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	old_value(%rip), %rdx
	leaq	old_dst(%rip), %rsi
	.p2align	4
.LBB3_1:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rcx,%rax,4), %ymm0, %ymm1
	vcmpltps	32(%rcx,%rax,4), %ymm0, %ymm2
	vcmpltps	64(%rcx,%rax,4), %ymm0, %ymm3
	vcmpltps	96(%rcx,%rax,4), %ymm0, %ymm4
	vmovups	(%rdx,%rax,4), %ymm5
	vmovups	32(%rdx,%rax,4), %ymm6
	vmovups	64(%rdx,%rax,4), %ymm7
	vmovups	96(%rdx,%rax,4), %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%rax,4)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%rax,4)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%rax,4)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%rax,4)
	addq	$32, %rax
	cmpq	$8192, %rax                     # imm = 0x2000
	jne	.LBB3_1
# %bb.2:
	vzeroupper
	retq
.Lfunc_end3:
	.size	bench_conditional_store, .Lfunc_end3-bench_conditional_store
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_constant            # -- Begin function bench_kcond_constant
	.prefalign	4, .Lfunc_end4, nop
	.type	bench_kcond_constant,@function
bench_kcond_constant:                   # @bench_kcond_constant
	.cfi_startproc
# %bb.0:
	xorl	%eax, %eax
	leaq	cond_c(%rip), %rcx
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	value_c(%rip), %rdx
	leaq	dst_c(%rip), %rsi
	.p2align	4
.LBB4_1:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rcx,%rax,4), %ymm0, %ymm1
	vcmpltps	32(%rcx,%rax,4), %ymm0, %ymm2
	vcmpltps	64(%rcx,%rax,4), %ymm0, %ymm3
	vcmpltps	96(%rcx,%rax,4), %ymm0, %ymm4
	vmovups	(%rdx,%rax,4), %ymm5
	vmovups	32(%rdx,%rax,4), %ymm6
	vmovups	64(%rdx,%rax,4), %ymm7
	vmovups	96(%rdx,%rax,4), %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%rax,4)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%rax,4)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%rax,4)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%rax,4)
	addq	$32, %rax
	cmpq	$65536, %rax                    # imm = 0x10000
	jne	.LBB4_1
# %bb.2:
	vzeroupper
	retq
.Lfunc_end4:
	.size	bench_kcond_constant, .Lfunc_end4-bench_kcond_constant
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_dynamic             # -- Begin function bench_kcond_dynamic
	.prefalign	4, .Lfunc_end5, nop
	.type	bench_kcond_dynamic,@function
bench_kcond_dynamic:                    # @bench_kcond_dynamic
	.cfi_startproc
# %bb.0:
	testl	%edi, %edi
	jle	.LBB5_16
# %bb.1:
	movl	%edi, %eax
	cmpl	$8, %edi
	jae	.LBB5_3
# %bb.2:
	xorl	%ecx, %ecx
	jmp	.LBB5_12
.LBB5_3:
	cmpl	$32, %edi
	jae	.LBB5_5
# %bb.4:
	xorl	%ecx, %ecx
	jmp	.LBB5_9
.LBB5_5:
	movl	%eax, %ecx
	andl	$2147483616, %ecx               # imm = 0x7FFFFFE0
	movl	%eax, %edx
	shrl	$5, %edx
	andl	$67108863, %edx                 # imm = 0x3FFFFFF
	shlq	$7, %rdx
	xorl	%esi, %esi
	leaq	cond_dyn(%rip), %rdi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	value_dyn(%rip), %r8
	leaq	dst_dyn(%rip), %r9
	.p2align	4
.LBB5_6:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rsi,%rdi), %ymm0, %ymm1
	vcmpltps	32(%rsi,%rdi), %ymm0, %ymm2
	vcmpltps	64(%rsi,%rdi), %ymm0, %ymm3
	vcmpltps	96(%rsi,%rdi), %ymm0, %ymm4
	vmaskmovps	(%rsi,%r8), %ymm1, %ymm5
	vmaskmovps	32(%rsi,%r8), %ymm2, %ymm6
	vmaskmovps	64(%rsi,%r8), %ymm3, %ymm7
	vmaskmovps	96(%rsi,%r8), %ymm4, %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%r9)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%r9)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%r9)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%r9)
	subq	$-128, %rsi
	cmpq	%rsi, %rdx
	jne	.LBB5_6
# %bb.7:
	cmpl	%eax, %ecx
	je	.LBB5_16
# %bb.8:
	testb	$24, %al
	je	.LBB5_12
.LBB5_9:
	movq	%rcx, %r8
	movl	%eax, %ecx
	andl	$2147483640, %ecx               # imm = 0x7FFFFFF8
	movq	%rcx, %rdx
	subq	%r8, %rdx
	leaq	(,%r8,4), %rsi
	leaq	dst_dyn(%rip), %rdi
	leaq	(%rdi,%r8,4), %rdi
	leaq	value_dyn(%rip), %r9
	leaq	(%r9,%r8,4), %r8
	xorl	%r9d, %r9d
	leaq	cond_dyn(%rip), %r10
	vxorps	%xmm0, %xmm0, %xmm0
	.p2align	4
.LBB5_10:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rsi,%r9,4), %r11
	vcmpltps	(%r10,%r11), %ymm0, %ymm1
	vmaskmovps	(%r8,%r9,4), %ymm1, %ymm2
	vmaskmovps	%ymm2, %ymm1, (%rdi,%r9,4)
	addq	$8, %r9
	cmpq	%r9, %rdx
	jne	.LBB5_10
# %bb.11:
	cmpl	%eax, %ecx
	jne	.LBB5_12
.LBB5_16:
	vzeroupper
	retq
.LBB5_12:
	subq	%rcx, %rax
	shlq	$2, %rcx
	xorl	%edx, %edx
	leaq	cond_dyn(%rip), %rsi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	value_dyn(%rip), %rdi
	leaq	dst_dyn(%rip), %r8
	jmp	.LBB5_13
	.p2align	4
.LBB5_15:                               #   in Loop: Header=BB5_13 Depth=1
	incq	%rdx
	cmpq	%rdx, %rax
	je	.LBB5_16
.LBB5_13:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rcx,%rdx,4), %r9
	vmovss	(%rsi,%r9), %xmm1               # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	jbe	.LBB5_15
# %bb.14:                               #   in Loop: Header=BB5_13 Depth=1
	vmovss	(%rdi,%r9), %xmm1               # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%r8,%r9)
	jmp	.LBB5_15
.Lfunc_end5:
	.size	bench_kcond_dynamic, .Lfunc_end5-bench_kcond_dynamic
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_dynamic_and         # -- Begin function bench_kcond_dynamic_and
	.prefalign	4, .Lfunc_end6, nop
	.type	bench_kcond_dynamic_and,@function
bench_kcond_dynamic_and:                # @bench_kcond_dynamic_and
	.cfi_startproc
# %bb.0:
	testl	%edi, %edi
	jle	.LBB6_17
# %bb.1:
	movl	%edi, %eax
	cmpl	$8, %edi
	jae	.LBB6_3
# %bb.2:
	xorl	%ecx, %ecx
	jmp	.LBB6_12
.LBB6_3:
	cmpl	$32, %edi
	jae	.LBB6_5
# %bb.4:
	xorl	%ecx, %ecx
	jmp	.LBB6_9
.LBB6_5:
	movl	%eax, %ecx
	andl	$2147483616, %ecx               # imm = 0x7FFFFFE0
	movl	%eax, %edx
	shrl	$5, %edx
	andl	$67108863, %edx                 # imm = 0x3FFFFFF
	shlq	$7, %rdx
	xorl	%esi, %esi
	leaq	cond_dyn(%rip), %rdi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	guard_dyn_b(%rip), %r8
	leaq	value_dyn(%rip), %r9
	leaq	dst_dyn(%rip), %r10
	.p2align	4
.LBB6_6:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rsi,%rdi), %ymm0, %ymm1
	vcmpltps	32(%rsi,%rdi), %ymm0, %ymm2
	vcmpltps	64(%rsi,%rdi), %ymm0, %ymm3
	vcmpltps	96(%rsi,%rdi), %ymm0, %ymm4
	vmaskmovps	(%rsi,%r8), %ymm1, %ymm5
	vmaskmovps	32(%rsi,%r8), %ymm2, %ymm6
	vmaskmovps	64(%rsi,%r8), %ymm3, %ymm7
	vmaskmovps	96(%rsi,%r8), %ymm4, %ymm8
	vcmpltps	%ymm0, %ymm5, %ymm5
	vcmpltps	%ymm0, %ymm6, %ymm6
	vcmpltps	%ymm0, %ymm7, %ymm7
	vcmpltps	%ymm0, %ymm8, %ymm8
	vandps	%ymm5, %ymm1, %ymm1
	vmaskmovps	(%rsi,%r9), %ymm1, %ymm5
	vandps	%ymm6, %ymm2, %ymm2
	vmaskmovps	32(%rsi,%r9), %ymm2, %ymm6
	vandps	%ymm7, %ymm3, %ymm3
	vmaskmovps	64(%rsi,%r9), %ymm3, %ymm7
	vandps	%ymm4, %ymm8, %ymm4
	vmaskmovps	96(%rsi,%r9), %ymm4, %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%r10)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%r10)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%r10)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%r10)
	subq	$-128, %rsi
	cmpq	%rsi, %rdx
	jne	.LBB6_6
# %bb.7:
	cmpl	%eax, %ecx
	je	.LBB6_17
# %bb.8:
	testb	$24, %al
	je	.LBB6_12
.LBB6_9:
	pushq	%rbx
	.cfi_def_cfa_offset 16
	.cfi_offset %rbx, -16
	movq	%rcx, %r9
	movl	%eax, %ecx
	andl	$2147483640, %ecx               # imm = 0x7FFFFFF8
	movq	%rcx, %rdx
	subq	%r9, %rdx
	leaq	(,%r9,4), %rsi
	leaq	dst_dyn(%rip), %rdi
	leaq	(%rdi,%r9,4), %rdi
	leaq	value_dyn(%rip), %r8
	leaq	(%r8,%r9,4), %r8
	leaq	guard_dyn_b(%rip), %r10
	leaq	(%r10,%r9,4), %r9
	xorl	%r10d, %r10d
	leaq	cond_dyn(%rip), %r11
	vxorps	%xmm0, %xmm0, %xmm0
	.p2align	4
.LBB6_10:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rsi,%r10,4), %rbx
	vcmpltps	(%r11,%rbx), %ymm0, %ymm1
	vmaskmovps	(%r9,%r10,4), %ymm1, %ymm2
	vcmpltps	%ymm0, %ymm2, %ymm2
	vandps	%ymm2, %ymm1, %ymm1
	vmaskmovps	(%r8,%r10,4), %ymm1, %ymm2
	vmaskmovps	%ymm2, %ymm1, (%rdi,%r10,4)
	addq	$8, %r10
	cmpq	%r10, %rdx
	jne	.LBB6_10
# %bb.11:
	cmpl	%eax, %ecx
	popq	%rbx
	.cfi_def_cfa_offset 8
	.cfi_restore %rbx
	jne	.LBB6_12
.LBB6_17:
	vzeroupper
	retq
.LBB6_12:
	subq	%rcx, %rax
	shlq	$2, %rcx
	xorl	%edx, %edx
	leaq	cond_dyn(%rip), %rsi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	guard_dyn_b(%rip), %rdi
	leaq	value_dyn(%rip), %r8
	leaq	dst_dyn(%rip), %r9
	jmp	.LBB6_13
	.p2align	4
.LBB6_16:                               #   in Loop: Header=BB6_13 Depth=1
	incq	%rdx
	cmpq	%rdx, %rax
	je	.LBB6_17
.LBB6_13:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rcx,%rdx,4), %r10
	vmovss	(%rsi,%r10), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	jbe	.LBB6_16
# %bb.14:                               #   in Loop: Header=BB6_13 Depth=1
	vucomiss	(%rdi,%r10), %xmm0
	jbe	.LBB6_16
# %bb.15:                               #   in Loop: Header=BB6_13 Depth=1
	vmovss	(%r8,%r10), %xmm1               # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%r9,%r10)
	jmp	.LBB6_16
.Lfunc_end6:
	.size	bench_kcond_dynamic_and, .Lfunc_end6-bench_kcond_dynamic_and
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_dynamic_or          # -- Begin function bench_kcond_dynamic_or
	.prefalign	4, .Lfunc_end7, nop
	.type	bench_kcond_dynamic_or,@function
bench_kcond_dynamic_or:                 # @bench_kcond_dynamic_or
	.cfi_startproc
# %bb.0:
	testl	%edi, %edi
	jle	.LBB7_17
# %bb.1:
	movl	%edi, %eax
	cmpl	$8, %edi
	jae	.LBB7_3
# %bb.2:
	xorl	%ecx, %ecx
	jmp	.LBB7_12
.LBB7_3:
	cmpl	$32, %edi
	jae	.LBB7_5
# %bb.4:
	xorl	%ecx, %ecx
	jmp	.LBB7_9
.LBB7_5:
	movl	%eax, %ecx
	andl	$2147483616, %ecx               # imm = 0x7FFFFFE0
	movl	%eax, %edx
	shrl	$5, %edx
	andl	$67108863, %edx                 # imm = 0x3FFFFFF
	shlq	$7, %rdx
	xorl	%esi, %esi
	leaq	cond_dyn(%rip), %rdi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	guard_dyn_b(%rip), %r8
	leaq	value_dyn(%rip), %r9
	leaq	dst_dyn(%rip), %r10
	.p2align	4
.LBB7_6:                                # =>This Inner Loop Header: Depth=1
	vmovups	(%rsi,%rdi), %ymm1
	vmovups	32(%rsi,%rdi), %ymm2
	vmovups	64(%rsi,%rdi), %ymm3
	vmovups	96(%rsi,%rdi), %ymm4
	vcmpltps	%ymm1, %ymm0, %ymm5
	vcmpnltps	%ymm1, %ymm0, %ymm1
	vcmpltps	%ymm2, %ymm0, %ymm6
	vcmpnltps	%ymm2, %ymm0, %ymm2
	vcmpltps	%ymm3, %ymm0, %ymm7
	vmaskmovps	(%rsi,%r8), %ymm1, %ymm1
	vcmpnltps	%ymm3, %ymm0, %ymm3
	vmaskmovps	32(%rsi,%r8), %ymm2, %ymm2
	vcmpltps	%ymm4, %ymm0, %ymm8
	vmaskmovps	64(%rsi,%r8), %ymm3, %ymm3
	vcmpnltps	%ymm4, %ymm0, %ymm4
	vmaskmovps	96(%rsi,%r8), %ymm4, %ymm4
	vcmpltps	%ymm0, %ymm1, %ymm1
	vorps	%ymm1, %ymm5, %ymm1
	vcmpltps	%ymm0, %ymm2, %ymm2
	vorps	%ymm2, %ymm6, %ymm2
	vcmpltps	%ymm0, %ymm3, %ymm3
	vmaskmovps	(%rsi,%r9), %ymm1, %ymm5
	vorps	%ymm3, %ymm7, %ymm3
	vmaskmovps	32(%rsi,%r9), %ymm2, %ymm6
	vcmpltps	%ymm0, %ymm4, %ymm4
	vmaskmovps	64(%rsi,%r9), %ymm3, %ymm7
	vorps	%ymm4, %ymm8, %ymm4
	vmaskmovps	96(%rsi,%r9), %ymm4, %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%r10)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%r10)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%r10)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%r10)
	subq	$-128, %rsi
	cmpq	%rsi, %rdx
	jne	.LBB7_6
# %bb.7:
	cmpl	%eax, %ecx
	je	.LBB7_17
# %bb.8:
	testb	$24, %al
	je	.LBB7_12
.LBB7_9:
	pushq	%rbx
	.cfi_def_cfa_offset 16
	.cfi_offset %rbx, -16
	movq	%rcx, %r9
	movl	%eax, %ecx
	andl	$2147483640, %ecx               # imm = 0x7FFFFFF8
	movq	%rcx, %rdx
	subq	%r9, %rdx
	leaq	(,%r9,4), %rsi
	leaq	dst_dyn(%rip), %rdi
	leaq	(%rdi,%r9,4), %rdi
	leaq	value_dyn(%rip), %r8
	leaq	(%r8,%r9,4), %r8
	leaq	guard_dyn_b(%rip), %r10
	leaq	(%r10,%r9,4), %r9
	xorl	%r10d, %r10d
	leaq	cond_dyn(%rip), %r11
	vxorps	%xmm0, %xmm0, %xmm0
	.p2align	4
.LBB7_10:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rsi,%r10,4), %rbx
	vmovups	(%r11,%rbx), %ymm1
	vcmpltps	%ymm1, %ymm0, %ymm2
	vcmpnltps	%ymm1, %ymm0, %ymm1
	vmaskmovps	(%r9,%r10,4), %ymm1, %ymm1
	vcmpltps	%ymm0, %ymm1, %ymm1
	vorps	%ymm1, %ymm2, %ymm1
	vmaskmovps	(%r8,%r10,4), %ymm1, %ymm2
	vmaskmovps	%ymm2, %ymm1, (%rdi,%r10,4)
	addq	$8, %r10
	cmpq	%r10, %rdx
	jne	.LBB7_10
# %bb.11:
	cmpl	%eax, %ecx
	popq	%rbx
	.cfi_def_cfa_offset 8
	.cfi_restore %rbx
	jne	.LBB7_12
.LBB7_17:
	vzeroupper
	retq
.LBB7_12:
	subq	%rcx, %rax
	shlq	$2, %rcx
	xorl	%edx, %edx
	leaq	cond_dyn(%rip), %rsi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	value_dyn(%rip), %rdi
	leaq	dst_dyn(%rip), %r8
	leaq	guard_dyn_b(%rip), %r9
	jmp	.LBB7_13
	.p2align	4
.LBB7_15:                               #   in Loop: Header=BB7_13 Depth=1
	vmovss	(%rdi,%r10), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%r8,%r10)
.LBB7_16:                               #   in Loop: Header=BB7_13 Depth=1
	incq	%rdx
	cmpq	%rdx, %rax
	je	.LBB7_17
.LBB7_13:                               # =>This Inner Loop Header: Depth=1
	leaq	(%rcx,%rdx,4), %r10
	vmovss	(%rsi,%r10), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	ja	.LBB7_15
# %bb.14:                               #   in Loop: Header=BB7_13 Depth=1
	vucomiss	(%r9,%r10), %xmm0
	ja	.LBB7_15
	jmp	.LBB7_16
.Lfunc_end7:
	.size	bench_kcond_dynamic_or, .Lfunc_end7-bench_kcond_dynamic_or
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_dynamic_mixed       # -- Begin function bench_kcond_dynamic_mixed
	.prefalign	4, .Lfunc_end8, nop
	.type	bench_kcond_dynamic_mixed,@function
bench_kcond_dynamic_mixed:              # @bench_kcond_dynamic_mixed
	.cfi_startproc
# %bb.0:
	testl	%edi, %edi
	jle	.LBB8_12
# %bb.1:
	movl	%edi, %eax
	cmpl	$8, %edi
	jae	.LBB8_3
# %bb.2:
	xorl	%ecx, %ecx
	jmp	.LBB8_6
.LBB8_3:
	movl	%eax, %ecx
	andl	$2147483640, %ecx               # imm = 0x7FFFFFF8
	movl	%eax, %edx
	shrl	$3, %edx
	andl	$268435455, %edx                # imm = 0xFFFFFFF
	shlq	$5, %rdx
	xorl	%esi, %esi
	leaq	cond_dyn(%rip), %rdi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	guard_dyn_b(%rip), %r8
	leaq	guard_dyn_c(%rip), %r9
	leaq	value_dyn(%rip), %r10
	leaq	dst_dyn(%rip), %r11
	.p2align	4
.LBB8_4:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rsi,%rdi), %ymm0, %ymm1
	vmaskmovps	(%rsi,%r8), %ymm1, %ymm2
	vcmpnltps	%ymm2, %ymm0, %ymm3
	vandps	%ymm3, %ymm1, %ymm3
	vmaskmovps	(%rsi,%r9), %ymm3, %ymm4
	vcmpltps	%ymm2, %ymm0, %ymm2
	vcmpltps	%ymm0, %ymm4, %ymm4
	vandps	%ymm4, %ymm3, %ymm3
	vandps	%ymm2, %ymm1, %ymm1
	vorps	%ymm1, %ymm3, %ymm1
	vmaskmovps	(%rsi,%r10), %ymm1, %ymm2
	vmaskmovps	%ymm2, %ymm1, (%rsi,%r11)
	addq	$32, %rsi
	cmpq	%rsi, %rdx
	jne	.LBB8_4
# %bb.5:
	cmpl	%eax, %ecx
	jne	.LBB8_6
.LBB8_12:
	vzeroupper
	retq
.LBB8_6:
	subq	%rcx, %rax
	shlq	$2, %rcx
	xorl	%edx, %edx
	leaq	cond_dyn(%rip), %rsi
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	guard_dyn_b(%rip), %rdi
	leaq	value_dyn(%rip), %r8
	leaq	dst_dyn(%rip), %r9
	leaq	guard_dyn_c(%rip), %r10
	jmp	.LBB8_7
	.p2align	4
.LBB8_10:                               #   in Loop: Header=BB8_7 Depth=1
	vmovss	(%r8,%r11), %xmm1               # xmm1 = mem[0],zero,zero,zero
	vmovss	%xmm1, (%r9,%r11)
.LBB8_11:                               #   in Loop: Header=BB8_7 Depth=1
	incq	%rdx
	cmpq	%rdx, %rax
	je	.LBB8_12
.LBB8_7:                                # =>This Inner Loop Header: Depth=1
	leaq	(%rcx,%rdx,4), %r11
	vmovss	(%rsi,%r11), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	jbe	.LBB8_11
# %bb.8:                                #   in Loop: Header=BB8_7 Depth=1
	vmovss	(%rdi,%r11), %xmm1              # xmm1 = mem[0],zero,zero,zero
	vucomiss	%xmm0, %xmm1
	ja	.LBB8_10
# %bb.9:                                #   in Loop: Header=BB8_7 Depth=1
	vucomiss	(%r10,%r11), %xmm0
	ja	.LBB8_10
	jmp	.LBB8_11
.Lfunc_end8:
	.size	bench_kcond_dynamic_mixed, .Lfunc_end8-bench_kcond_dynamic_mixed
	.cfi_endproc
                                        # -- End function
	.globl	bench_kcond_odd                 # -- Begin function bench_kcond_odd
	.prefalign	4, .Lfunc_end9, nop
	.type	bench_kcond_odd,@function
bench_kcond_odd:                        # @bench_kcond_odd
	.cfi_startproc
# %bb.0:
	xorl	%eax, %eax
	leaq	cond_odd(%rip), %rcx
	vxorps	%xmm0, %xmm0, %xmm0
	leaq	value_odd(%rip), %rdx
	leaq	dst_odd(%rip), %rsi
	.p2align	4
.LBB9_1:                                # =>This Inner Loop Header: Depth=1
	vcmpltps	(%rcx,%rax,4), %ymm0, %ymm1
	vcmpltps	32(%rcx,%rax,4), %ymm0, %ymm2
	vcmpltps	64(%rcx,%rax,4), %ymm0, %ymm3
	vcmpltps	96(%rcx,%rax,4), %ymm0, %ymm4
	vmovups	(%rdx,%rax,4), %ymm5
	vmovups	32(%rdx,%rax,4), %ymm6
	vmovups	64(%rdx,%rax,4), %ymm7
	vmovups	96(%rdx,%rax,4), %ymm8
	vmaskmovps	%ymm5, %ymm1, (%rsi,%rax,4)
	vmaskmovps	%ymm6, %ymm2, 32(%rsi,%rax,4)
	vmaskmovps	%ymm7, %ymm3, 64(%rsi,%rax,4)
	vmaskmovps	%ymm8, %ymm4, 96(%rsi,%rax,4)
	addq	$32, %rax
	cmpq	$8192, %rax                     # imm = 0x2000
	jne	.LBB9_1
# %bb.2:
	vmovss	cond_odd+32768(%rip), %xmm0     # xmm0 = mem[0],zero,zero,zero
	vxorps	%xmm1, %xmm1, %xmm1
	vucomiss	%xmm1, %xmm0
	jbe	.LBB9_4
# %bb.3:
	vmovss	value_odd+32768(%rip), %xmm0    # xmm0 = mem[0],zero,zero,zero
	vmovss	%xmm0, dst_odd+32768(%rip)
.LBB9_4:
	vzeroupper
	retq
.Lfunc_end9:
	.size	bench_kcond_odd, .Lfunc_end9-bench_kcond_odd
	.cfi_endproc
                                        # -- End function
	.type	abs_src,@object                 # @abs_src
	.bss
	.globl	abs_src
	.p2align	4, 0x0
abs_src:
	.zero	32768
	.size	abs_src, 32768

	.type	abs_dst,@object                 # @abs_dst
	.globl	abs_dst
	.p2align	4, 0x0
abs_dst:
	.zero	32768
	.size	abs_dst, 32768

	.type	old_cond,@object                # @old_cond
	.globl	old_cond
	.p2align	4, 0x0
old_cond:
	.zero	32768
	.size	old_cond, 32768

	.type	old_value,@object               # @old_value
	.globl	old_value
	.p2align	4, 0x0
old_value:
	.zero	32768
	.size	old_value, 32768

	.type	old_dst,@object                 # @old_dst
	.globl	old_dst
	.p2align	4, 0x0
old_dst:
	.zero	32768
	.size	old_dst, 32768

	.type	cond_c,@object                  # @cond_c
	.globl	cond_c
	.p2align	4, 0x0
cond_c:
	.zero	262144
	.size	cond_c, 262144

	.type	value_c,@object                 # @value_c
	.globl	value_c
	.p2align	4, 0x0
value_c:
	.zero	262144
	.size	value_c, 262144

	.type	dst_c,@object                   # @dst_c
	.globl	dst_c
	.p2align	4, 0x0
dst_c:
	.zero	262144
	.size	dst_c, 262144

	.type	cond_dyn,@object                # @cond_dyn
	.globl	cond_dyn
	.p2align	4, 0x0
cond_dyn:
	.zero	16384
	.size	cond_dyn, 16384

	.type	value_dyn,@object               # @value_dyn
	.globl	value_dyn
	.p2align	4, 0x0
value_dyn:
	.zero	16384
	.size	value_dyn, 16384

	.type	dst_dyn,@object                 # @dst_dyn
	.globl	dst_dyn
	.p2align	4, 0x0
dst_dyn:
	.zero	16384
	.size	dst_dyn, 16384

	.type	guard_dyn_b,@object             # @guard_dyn_b
	.globl	guard_dyn_b
	.p2align	4, 0x0
guard_dyn_b:
	.zero	16384
	.size	guard_dyn_b, 16384

	.type	guard_dyn_c,@object             # @guard_dyn_c
	.globl	guard_dyn_c
	.p2align	4, 0x0
guard_dyn_c:
	.zero	16384
	.size	guard_dyn_c, 16384

	.type	cond_odd,@object                # @cond_odd
	.globl	cond_odd
	.p2align	4, 0x0
cond_odd:
	.zero	32772
	.size	cond_odd, 32772

	.type	value_odd,@object               # @value_odd
	.globl	value_odd
	.p2align	4, 0x0
value_odd:
	.zero	32772
	.size	value_odd, 32772

	.type	dst_odd,@object                 # @dst_odd
	.globl	dst_odd
	.p2align	4, 0x0
dst_odd:
	.zero	32772
	.size	dst_odd, 32772

	.type	sel_cond,@object                # @sel_cond
	.globl	sel_cond
	.p2align	4, 0x0
sel_cond:
	.zero	32768
	.size	sel_cond, 32768

	.type	sel_true,@object                # @sel_true
	.globl	sel_true
	.p2align	4, 0x0
sel_true:
	.zero	32768
	.size	sel_true, 32768

	.type	sel_false,@object               # @sel_false
	.globl	sel_false
	.p2align	4, 0x0
sel_false:
	.zero	32768
	.size	sel_false, 32768

	.type	sel_dst,@object                 # @sel_dst
	.globl	sel_dst
	.p2align	4, 0x0
sel_dst:
	.zero	32768
	.size	sel_dst, 32768

	.type	ch_a,@object                    # @ch_a
	.globl	ch_a
	.p2align	4, 0x0
ch_a:
	.zero	16384
	.size	ch_a, 16384

	.type	ch_b,@object                    # @ch_b
	.globl	ch_b
	.p2align	4, 0x0
ch_b:
	.zero	16384
	.size	ch_b, 16384

	.type	ch_x,@object                    # @ch_x
	.globl	ch_x
	.p2align	4, 0x0
ch_x:
	.zero	16384
	.size	ch_x, 16384

	.type	ch_y,@object                    # @ch_y
	.globl	ch_y
	.p2align	4, 0x0
ch_y:
	.zero	16384
	.size	ch_y, 16384

	.type	ch_z,@object                    # @ch_z
	.globl	ch_z
	.p2align	4, 0x0
ch_z:
	.zero	16384
	.size	ch_z, 16384

	.type	ch_dst,@object                  # @ch_dst
	.globl	ch_dst
	.p2align	4, 0x0
ch_dst:
	.zero	16384
	.size	ch_dst, 16384

	.ident	"clang version 23.1.7 (https://github.com/llvm/llvm-project 6532c21545b74e8dbc62183785d397da73e2442e)"
	.section	".note.GNU-stack","",@progbits
	.addrsig
