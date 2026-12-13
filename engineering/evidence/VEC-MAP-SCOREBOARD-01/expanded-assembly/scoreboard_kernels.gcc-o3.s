	.file	"scoreboard_kernels.c"
	.text
	.p2align 4
	.globl	bench_abs_ternary
	.type	bench_abs_ternary, @function
bench_abs_ternary:
.LFB0:
	.cfi_startproc
	vbroadcastss	.LC1(%rip), %ymm4
	xorl	%eax, %eax
	vxorps	%xmm3, %xmm3, %xmm3
	.p2align 6
	.p2align 4
	.p2align 3
.L2:
	vmovaps	abs_src(%rax), %ymm1
	addq	$32, %rax
	vcmpltps	%ymm1, %ymm3, %ymm2
	vxorps	%ymm4, %ymm1, %ymm0
	vblendvps	%ymm2, %ymm1, %ymm0, %ymm0
	vmovaps	%ymm0, abs_dst-32(%rax)
	cmpq	$32768, %rax
	jne	.L2
	vzeroupper
	ret
	.cfi_endproc
.LFE0:
	.size	bench_abs_ternary, .-bench_abs_ternary
	.p2align 4
	.globl	bench_select_of_load
	.type	bench_select_of_load, @function
bench_select_of_load:
.LFB1:
	.cfi_startproc
	testl	%r8d, %r8d
	jle	.L45
	pushq	%rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	leal	-1(%r8), %r9d
	movl	%r8d, %r10d
	movq	%rsp, %rbp
	.cfi_def_cfa_register 6
	pushq	%rbx
	.cfi_offset 3, -24
	cmpl	$2, %r9d
	jbe	.L7
	leaq	-4(%rcx), %rax
	movq	%rax, %r11
	subq	%rdi, %r11
	cmpq	$24, %r11
	movq	%rax, %r11
	seta	%bl
	subq	%rdx, %r11
	cmpq	$24, %r11
	seta	%r11b
	testb	%r11b, %bl
	je	.L7
	subq	%rsi, %rax
	cmpq	$24, %rax
	jbe	.L7
	vpcmpeqd	%ymm5, %ymm5, %ymm5
	vpxor	%xmm6, %xmm6, %xmm6
	cmpl	$6, %r9d
	jbe	.L24
	movl	%r8d, %r9d
	vmovaps	%ymm6, %ymm4
	vmovdqa	%ymm5, %ymm3
	xorl	%eax, %eax
	shrl	$3, %r9d
	movl	%r9d, %r10d
	salq	$5, %r10
	.p2align 6
	.p2align 4
	.p2align 3
.L9:
	vmovups	(%rdi,%rax), %ymm1
	vcmpltps	%ymm4, %ymm1, %ymm1
	vmaskmovps	(%rsi,%rax), %ymm1, %ymm2
	vpxor	%ymm1, %ymm3, %ymm0
	vmaskmovps	(%rdx,%rax), %ymm0, %ymm0
	vblendvps	%ymm1, %ymm2, %ymm0, %ymm0
	vmovups	%ymm0, (%rcx,%rax)
	addq	$32, %rax
	cmpq	%r10, %rax
	jne	.L9
	leal	0(,%r9,8), %eax
	cmpl	%eax, %r8d
	je	.L42
	movl	%r8d, %r10d
	movl	%eax, %r9d
	subl	%eax, %r10d
	leal	-1(%r10), %r11d
	cmpl	$2, %r11d
	jbe	.L10
.L8:
	vmovups	(%rdi,%rax,4), %xmm1
	vcmpltps	%xmm6, %xmm1, %xmm1
	vmaskmovps	(%rsi,%rax,4), %xmm1, %xmm2
	vpxor	%xmm1, %xmm5, %xmm0
	vmaskmovps	(%rdx,%rax,4), %xmm0, %xmm0
	vblendvps	%xmm1, %xmm2, %xmm0, %xmm0
	vmovups	%xmm0, (%rcx,%rax,4)
	movl	%r10d, %eax
	andl	$-4, %eax
	andl	$3, %r10d
	je	.L42
	addl	%eax, %r9d
.L10:
	movl	%r9d, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	(%rdi,%rax,4), %xmm0
	ja	.L49
	vmovss	(%rdx,%rax,4), %xmm0
.L13:
	leal	1(%r9), %r10d
	vmovss	%xmm0, (%rcx,%rax,4)
	cmpl	%r10d, %r8d
	jle	.L42
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	4(%rdi,%rax,4), %xmm0
	ja	.L50
	vmovss	4(%rdx,%rax,4), %xmm0
.L16:
	addl	$2, %r9d
	vmovss	%xmm0, 4(%rcx,%rax,4)
	cmpl	%r9d, %r8d
	jle	.L42
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	8(%rdi,%rax,4), %xmm0
	ja	.L51
	vmovss	8(%rdx,%rax,4), %xmm0
.L19:
	vmovss	%xmm0, 8(%rcx,%rax,4)
	vzeroupper
.L43:
	movq	-8(%rbp), %rbx
	leave
	.cfi_remember_state
	.cfi_def_cfa 7, 8
	ret
	.p2align 4,,10
	.p2align 3
.L42:
	.cfi_restore_state
	vzeroupper
	movq	-8(%rbp), %rbx
	leave
	.cfi_remember_state
	.cfi_def_cfa 7, 8
	ret
	.p2align 4,,10
	.p2align 3
.L49:
	.cfi_restore_state
	vmovss	(%rsi,%rax,4), %xmm0
	jmp	.L13
	.p2align 4,,10
	.p2align 3
.L50:
	vmovss	4(%rsi,%rax,4), %xmm0
	jmp	.L16
	.p2align 4,,10
	.p2align 3
.L7:
	movl	%r8d, %r8d
	xorl	%eax, %eax
	vxorps	%xmm1, %xmm1, %xmm1
	salq	$2, %r8
.L23:
	vcomiss	(%rdi,%rax), %xmm1
	ja	.L52
.L38:
	vmovss	(%rdx,%rax), %xmm0
	vmovss	%xmm0, (%rcx,%rax)
	addq	$4, %rax
	cmpq	%r8, %rax
	je	.L43
	vcomiss	(%rdi,%rax), %xmm1
	jbe	.L38
.L52:
	vmovss	(%rsi,%rax), %xmm0
	vmovss	%xmm0, (%rcx,%rax)
	addq	$4, %rax
	cmpq	%rax, %r8
	jne	.L23
	jmp	.L43
	.p2align 4,,10
	.p2align 3
.L51:
	vmovss	8(%rsi,%rax,4), %xmm0
	jmp	.L19
	.p2align 4,,10
	.p2align 3
.L45:
	.cfi_def_cfa 7, 8
	.cfi_restore 3
	.cfi_restore 6
	ret
.L24:
	.cfi_def_cfa 6, 16
	.cfi_offset 3, -24
	.cfi_offset 6, -16
	xorl	%eax, %eax
	xorl	%r9d, %r9d
	jmp	.L8
	.cfi_endproc
.LFE1:
	.size	bench_select_of_load, .-bench_select_of_load
	.p2align 4
	.globl	bench_ksel_ch
	.type	bench_ksel_ch, @function
bench_ksel_ch:
.LFB2:
	.cfi_startproc
	pushq	%rbp
	.cfi_def_cfa_offset 16
	.cfi_offset 6, -16
	movq	%rsp, %rbp
	.cfi_def_cfa_register 6
	subq	$24, %rsp
	movl	16(%rbp), %r10d
	testl	%r10d, %r10d
	jle	.L107
	movq	%r12, -16(%rbp)
	.cfi_offset 12, -32
	leal	-1(%r10), %r12d
	movq	%rcx, %r11
	movq	%rbx, -24(%rbp)
	.cfi_offset 3, -40
	movl	%r10d, %ebx
	cmpl	$2, %r12d
	jbe	.L55
	leaq	-4(%r9), %rax
	movq	%r13, -8(%rbp)
	.cfi_offset 13, -24
	movq	%rax, %rcx
	movq	%rax, %r13
	subq	%rdi, %rcx
	cmpq	$24, %rcx
	seta	%cl
	subq	%rsi, %r13
	cmpq	$24, %r13
	seta	%r13b
	andl	%r13d, %ecx
	movq	%rax, %r13
	subq	%r8, %r13
	cmpq	$24, %r13
	seta	%r13b
	andl	%r13d, %ecx
	movq	%rax, %r13
	subq	%r11, %r13
	cmpq	$24, %r13
	seta	%r13b
	testb	%r13b, %cl
	je	.L110
	subq	%rdx, %rax
	cmpq	$24, %rax
	jbe	.L110
	vpcmpeqd	%ymm7, %ymm7, %ymm7
	vpxor	%xmm8, %xmm8, %xmm8
	cmpl	$6, %r12d
	jbe	.L80
	movl	%r10d, %ecx
	vmovaps	%ymm8, %ymm6
	vmovdqa	%ymm7, %ymm5
	xorl	%eax, %eax
	shrl	$3, %ecx
	movl	%ecx, %ebx
	salq	$5, %rbx
	.p2align 4
	.p2align 3
.L57:
	vmovups	(%rdi,%rax), %ymm0
	vcmpltps	%ymm0, %ymm6, %ymm4
	vcmpltps	(%rsi,%rax), %ymm0, %ymm0
	vpandn	%ymm0, %ymm4, %ymm2
	vpand	%ymm4, %ymm0, %ymm3
	vmaskmovps	(%r11,%rax), %ymm2, %ymm2
	vpxor	%ymm0, %ymm5, %ymm1
	vmaskmovps	(%rdx,%rax), %ymm3, %ymm3
	vblendvps	%ymm4, %ymm3, %ymm2, %ymm2
	vmaskmovps	(%r8,%rax), %ymm1, %ymm1
	vblendvps	%ymm0, %ymm2, %ymm1, %ymm0
	vmovups	%ymm0, (%r9,%rax)
	addq	$32, %rax
	cmpq	%rbx, %rax
	jne	.L57
	leal	0(,%rcx,8), %eax
	cmpl	%eax, %r10d
	je	.L106
	movl	%r10d, %ebx
	movl	%eax, %ecx
	subl	%eax, %ebx
	leal	-1(%rbx), %r12d
	cmpl	$2, %r12d
	jbe	.L58
.L56:
	vmovups	(%rdi,%rax,4), %xmm2
	vcmpltps	%xmm2, %xmm8, %xmm1
	vcmpltps	(%rsi,%rax,4), %xmm2, %xmm2
	vpandn	%xmm2, %xmm1, %xmm3
	vpand	%xmm1, %xmm2, %xmm4
	vmaskmovps	(%r11,%rax,4), %xmm3, %xmm3
	vpxor	%xmm2, %xmm7, %xmm0
	vmaskmovps	(%rdx,%rax,4), %xmm4, %xmm4
	vblendvps	%xmm1, %xmm4, %xmm3, %xmm1
	vmaskmovps	(%r8,%rax,4), %xmm0, %xmm0
	vblendvps	%xmm2, %xmm1, %xmm0, %xmm0
	vmovups	%xmm0, (%r9,%rax,4)
	movl	%ebx, %eax
	andl	$-4, %eax
	andl	$3, %ebx
	je	.L106
	addl	%eax, %ecx
.L58:
	movl	%ecx, %eax
	vmovss	(%rdi,%rax,4), %xmm0
	vmovss	(%rsi,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L95
	vxorps	%xmm1, %xmm1, %xmm1
	vcomiss	%xmm1, %xmm0
	jbe	.L96
	vmovss	(%rdx,%rax,4), %xmm0
	jmp	.L63
	.p2align 4,,10
	.p2align 3
.L97:
	vmovss	4(%r8,%rax,4), %xmm0
.L68:
	addl	$2, %ecx
	vmovss	%xmm0, 4(%r9,%rax,4)
	cmpl	%ecx, %r10d
	jle	.L106
	vmovss	8(%rdi,%rax,4), %xmm0
	vmovss	8(%rsi,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	ja	.L69
	vmovss	8(%r8,%rax,4), %xmm0
.L71:
	vmovss	%xmm0, 8(%r9,%rax,4)
	vzeroupper
	movq	-24(%rbp), %rbx
	.cfi_restore 3
	movq	-16(%rbp), %r12
	.cfi_restore 12
	movq	-8(%rbp), %r13
	.cfi_restore 13
.L107:
	leave
	.cfi_def_cfa 7, 8
	ret
	.p2align 4,,10
	.p2align 3
.L106:
	.cfi_def_cfa 6, 16
	.cfi_offset 3, -40
	.cfi_offset 12, -32
	.cfi_offset 13, -24
	vzeroupper
	movq	-24(%rbp), %rbx
	.cfi_remember_state
	.cfi_restore 3
	movq	-16(%rbp), %r12
	.cfi_restore 12
	movq	-8(%rbp), %r13
	.cfi_restore 13
	leave
	.cfi_def_cfa 7, 8
	ret
	.p2align 4,,10
	.p2align 3
.L95:
	.cfi_restore_state
	vmovss	(%r8,%rax,4), %xmm0
.L63:
	leal	1(%rcx), %ebx
	vmovss	%xmm0, (%r9,%rax,4)
	cmpl	%ebx, %r10d
	jle	.L106
	vmovss	4(%rdi,%rax,4), %xmm0
	vmovss	4(%rsi,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L97
	vxorps	%xmm1, %xmm1, %xmm1
	vcomiss	%xmm1, %xmm0
	jbe	.L98
	vmovss	4(%rdx,%rax,4), %xmm0
	jmp	.L68
	.p2align 4,,10
	.p2align 3
.L69:
	vxorps	%xmm1, %xmm1, %xmm1
	vcomiss	%xmm1, %xmm0
	jbe	.L111
	vmovss	8(%rdx,%rax,4), %xmm0
	jmp	.L71
	.p2align 4,,10
	.p2align 3
.L96:
	vmovss	(%r11,%rax,4), %xmm0
	jmp	.L63
.L98:
	vmovss	4(%r11,%rax,4), %xmm0
	jmp	.L68
.L110:
	movq	-8(%rbp), %r13
	.cfi_restore 13
.L55:
	salq	$2, %r10
	xorl	%eax, %eax
	vxorps	%xmm2, %xmm2, %xmm2
	jmp	.L79
	.p2align 4,,10
	.p2align 3
.L113:
	vcomiss	%xmm2, %xmm0
	jbe	.L102
	vmovss	(%rdx,%rax), %xmm0
.L78:
	vmovss	%xmm0, (%r9,%rax)
	addq	$4, %rax
	cmpq	%rax, %r10
	je	.L112
.L79:
	vmovss	(%rdi,%rax), %xmm0
	vmovss	(%rsi,%rax), %xmm1
	vcomiss	%xmm0, %xmm1
	ja	.L113
	vmovss	(%r8,%rax), %xmm0
	vmovss	%xmm0, (%r9,%rax)
	addq	$4, %rax
	cmpq	%rax, %r10
	jne	.L79
.L112:
	movq	-24(%rbp), %rbx
	.cfi_remember_state
	.cfi_restore 3
	movq	-16(%rbp), %r12
	.cfi_restore 12
	leave
	.cfi_def_cfa 7, 8
	ret
	.p2align 4,,10
	.p2align 3
.L102:
	.cfi_restore_state
	vmovss	(%r11,%rax), %xmm0
	jmp	.L78
.L111:
	.cfi_offset 13, -24
	vmovss	8(%r11,%rax,4), %xmm0
	jmp	.L71
.L80:
	xorl	%eax, %eax
	xorl	%ecx, %ecx
	jmp	.L56
	.cfi_endproc
.LFE2:
	.size	bench_ksel_ch, .-bench_ksel_ch
	.p2align 4
	.globl	bench_conditional_store
	.type	bench_conditional_store, @function
bench_conditional_store:
.LFB3:
	.cfi_startproc
	xorl	%eax, %eax
	vxorps	%xmm2, %xmm2, %xmm2
	.p2align 6
	.p2align 4
	.p2align 3
.L116:
	vcmpltps	old_cond(%rax), %ymm2, %ymm0
	vptest	%ymm0, %ymm0
	je	.L115
	vmovaps	old_value(%rax), %ymm1
	vmaskmovps	%ymm1, %ymm0, old_dst(%rax)
.L115:
	addq	$32, %rax
	cmpq	$32768, %rax
	jne	.L116
	vzeroupper
	ret
	.cfi_endproc
.LFE3:
	.size	bench_conditional_store, .-bench_conditional_store
	.p2align 4
	.globl	bench_kcond_constant
	.type	bench_kcond_constant, @function
bench_kcond_constant:
.LFB4:
	.cfi_startproc
	xorl	%eax, %eax
	vxorps	%xmm2, %xmm2, %xmm2
	.p2align 6
	.p2align 4
	.p2align 3
.L120:
	vcmpltps	cond_c(%rax), %ymm2, %ymm0
	vptest	%ymm0, %ymm0
	je	.L119
	vmovaps	value_c(%rax), %ymm1
	vmaskmovps	%ymm1, %ymm0, dst_c(%rax)
.L119:
	addq	$32, %rax
	cmpq	$262144, %rax
	jne	.L120
	vzeroupper
	ret
	.cfi_endproc
.LFE4:
	.size	bench_kcond_constant, .-bench_kcond_constant
	.p2align 4
	.globl	bench_kcond_dynamic
	.type	bench_kcond_dynamic, @function
bench_kcond_dynamic:
.LFB5:
	.cfi_startproc
	testl	%edi, %edi
	jle	.L140
	leal	-1(%rdi), %eax
	vpxor	%xmm3, %xmm3, %xmm3
	cmpl	$6, %eax
	jbe	.L134
	movl	%edi, %ecx
	xorl	%eax, %eax
	vmovaps	%ymm3, %ymm2
	shrl	$3, %ecx
	movl	%ecx, %edx
	salq	$5, %rdx
	.p2align 6
	.p2align 4
	.p2align 3
.L126:
	vcmpltps	cond_dyn(%rax), %ymm2, %ymm0
	vptest	%ymm0, %ymm0
	je	.L125
	vmovaps	value_dyn(%rax), %ymm1
	vmaskmovps	%ymm1, %ymm0, dst_dyn(%rax)
.L125:
	addq	$32, %rax
	cmpq	%rax, %rdx
	jne	.L126
	leal	0(,%rcx,8), %eax
	cmpl	%eax, %edi
	je	.L139
	movl	%eax, %edx
	vzeroupper
.L124:
	movl	%edi, %esi
	subl	%eax, %esi
	leal	-1(%rsi), %ecx
	cmpl	$2, %ecx
	jbe	.L127
	vcmpltps	cond_dyn(,%rax,4), %xmm3, %xmm0
	movl	%esi, %ecx
	shrl	$2, %ecx
	vptest	%xmm0, %xmm0
	je	.L128
	vmovaps	value_dyn(,%rax,4), %xmm1
	vmaskmovps	%xmm1, %xmm0, dst_dyn(,%rax,4)
.L128:
	leal	0(,%rcx,4), %eax
	cmpl	%eax, %esi
	je	.L140
	addl	%eax, %edx
.L127:
	movl	%edx, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	vmovss	cond_dyn(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L129
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L129:
	leal	1(%rdx), %eax
	cmpl	%eax, %edi
	jle	.L140
	vmovss	cond_dyn(,%rax,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L131
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L131:
	addl	$2, %edx
	cmpl	%edx, %edi
	jle	.L140
	vmovss	cond_dyn(,%rdx,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L140
	vmovss	value_dyn(,%rdx,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rdx,4)
	ret
	.p2align 4,,10
	.p2align 3
.L139:
	vzeroupper
.L140:
	ret
.L134:
	xorl	%eax, %eax
	xorl	%edx, %edx
	jmp	.L124
	.cfi_endproc
.LFE5:
	.size	bench_kcond_dynamic, .-bench_kcond_dynamic
	.p2align 4
	.globl	bench_kcond_dynamic_and
	.type	bench_kcond_dynamic_and, @function
bench_kcond_dynamic_and:
.LFB6:
	.cfi_startproc
	testl	%edi, %edi
	jle	.L165
	leal	-1(%rdi), %eax
	vpxor	%xmm3, %xmm3, %xmm3
	cmpl	$6, %eax
	jbe	.L156
	movl	%edi, %edx
	xorl	%eax, %eax
	vmovaps	%ymm3, %ymm1
	shrl	$3, %edx
	movl	%edx, %ecx
	salq	$5, %rcx
	.p2align 6
	.p2align 4
	.p2align 3
.L145:
	vmovaps	guard_dyn_b(%rax), %ymm0
	vcmpltps	cond_dyn(%rax), %ymm1, %ymm2
	vcmpltps	%ymm1, %ymm0, %ymm0
	vpand	%ymm2, %ymm0, %ymm0
	vptest	%ymm0, %ymm0
	je	.L144
	vmovaps	value_dyn(%rax), %ymm2
	vmaskmovps	%ymm2, %ymm0, dst_dyn(%rax)
.L144:
	addq	$32, %rax
	cmpq	%rcx, %rax
	jne	.L145
	leal	0(,%rdx,8), %eax
	cmpl	%eax, %edi
	je	.L164
	movl	%eax, %edx
	vzeroupper
.L143:
	movl	%edi, %esi
	subl	%eax, %esi
	leal	-1(%rsi), %ecx
	cmpl	$2, %ecx
	jbe	.L146
	vmovaps	guard_dyn_b(,%rax,4), %xmm0
	movl	%esi, %ecx
	vcmpltps	cond_dyn(,%rax,4), %xmm3, %xmm1
	shrl	$2, %ecx
	vcmpltps	%xmm3, %xmm0, %xmm0
	vpand	%xmm1, %xmm0, %xmm0
	vptest	%xmm0, %xmm0
	je	.L147
	vmovaps	value_dyn(,%rax,4), %xmm1
	vmaskmovps	%xmm1, %xmm0, dst_dyn(,%rax,4)
.L147:
	leal	0(,%rcx,4), %eax
	cmpl	%eax, %esi
	je	.L165
	addl	%eax, %edx
.L146:
	movl	%edx, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	vmovss	cond_dyn(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L148
	vcomiss	guard_dyn_b(,%rax,4), %xmm0
	ja	.L166
.L148:
	leal	1(%rdx), %eax
	cmpl	%eax, %edi
	jle	.L165
.L168:
	vmovss	cond_dyn(,%rax,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L151
	vcomiss	guard_dyn_b(,%rax,4), %xmm0
	ja	.L167
.L151:
	addl	$2, %edx
	cmpl	%edx, %edi
	jle	.L165
	vmovss	cond_dyn(,%rdx,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L165
	vcomiss	guard_dyn_b(,%rdx,4), %xmm0
	jbe	.L165
	vmovss	value_dyn(,%rdx,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rdx,4)
	ret
	.p2align 4,,10
	.p2align 3
.L164:
	vzeroupper
.L165:
	ret
	.p2align 4,,10
	.p2align 3
.L166:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
	leal	1(%rdx), %eax
	cmpl	%eax, %edi
	jg	.L168
	ret
	.p2align 4,,10
	.p2align 3
.L167:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
	jmp	.L151
.L156:
	xorl	%eax, %eax
	xorl	%edx, %edx
	jmp	.L143
	.cfi_endproc
.LFE6:
	.size	bench_kcond_dynamic_and, .-bench_kcond_dynamic_and
	.p2align 4
	.globl	bench_kcond_dynamic_or
	.type	bench_kcond_dynamic_or, @function
bench_kcond_dynamic_or:
.LFB7:
	.cfi_startproc
	testl	%edi, %edi
	jle	.L189
	leal	-1(%rdi), %eax
	vpxor	%xmm3, %xmm3, %xmm3
	cmpl	$6, %eax
	jbe	.L185
	movl	%edi, %edx
	xorl	%eax, %eax
	vmovaps	%ymm3, %ymm1
	shrl	$3, %edx
	movl	%edx, %ecx
	salq	$5, %rcx
	.p2align 6
	.p2align 4
	.p2align 3
.L173:
	vmovaps	guard_dyn_b(%rax), %ymm0
	vcmpltps	cond_dyn(%rax), %ymm1, %ymm2
	vcmpltps	%ymm1, %ymm0, %ymm0
	vpor	%ymm2, %ymm0, %ymm0
	vptest	%ymm0, %ymm0
	je	.L172
	vmovaps	value_dyn(%rax), %ymm2
	vmaskmovps	%ymm2, %ymm0, dst_dyn(%rax)
.L172:
	addq	$32, %rax
	cmpq	%rcx, %rax
	jne	.L173
	leal	0(,%rdx,8), %eax
	cmpl	%eax, %edi
	je	.L188
	movl	%eax, %edx
	vzeroupper
.L171:
	movl	%edi, %esi
	subl	%eax, %esi
	leal	-1(%rsi), %ecx
	cmpl	$2, %ecx
	jbe	.L174
	vmovaps	guard_dyn_b(,%rax,4), %xmm0
	movl	%esi, %ecx
	vcmpltps	cond_dyn(,%rax,4), %xmm3, %xmm1
	shrl	$2, %ecx
	vcmpltps	%xmm3, %xmm0, %xmm0
	vpor	%xmm1, %xmm0, %xmm0
	vptest	%xmm0, %xmm0
	je	.L175
	vmovaps	value_dyn(,%rax,4), %xmm1
	vmaskmovps	%xmm1, %xmm0, dst_dyn(,%rax,4)
.L175:
	leal	0(,%rcx,4), %eax
	cmpl	%eax, %esi
	je	.L189
	addl	%eax, %edx
.L174:
	movl	%edx, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	vmovss	cond_dyn(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L190
.L176:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L177:
	leal	1(%rdx), %eax
	cmpl	%eax, %edi
	jle	.L189
	vmovss	cond_dyn(,%rax,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L191
.L179:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L180:
	addl	$2, %edx
	cmpl	%edx, %edi
	jle	.L189
	vmovss	cond_dyn(,%rdx,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L187
.L184:
	vmovss	value_dyn(,%rdx,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rdx,4)
	ret
	.p2align 4,,10
	.p2align 3
.L188:
	vzeroupper
.L189:
	ret
	.p2align 4,,10
	.p2align 3
.L190:
	vcomiss	guard_dyn_b(,%rax,4), %xmm0
	jbe	.L177
	jmp	.L176
	.p2align 4,,10
	.p2align 3
.L187:
	vcomiss	guard_dyn_b(,%rdx,4), %xmm0
	ja	.L184
	ret
	.p2align 4,,10
	.p2align 3
.L191:
	vcomiss	guard_dyn_b(,%rax,4), %xmm0
	jbe	.L180
	jmp	.L179
.L185:
	xorl	%eax, %eax
	xorl	%edx, %edx
	jmp	.L171
	.cfi_endproc
.LFE7:
	.size	bench_kcond_dynamic_or, .-bench_kcond_dynamic_or
	.p2align 4
	.globl	bench_kcond_dynamic_mixed
	.type	bench_kcond_dynamic_mixed, @function
bench_kcond_dynamic_mixed:
.LFB8:
	.cfi_startproc
	testl	%edi, %edi
	jle	.L216
	leal	-1(%rdi), %eax
	cmpl	$6, %eax
	jbe	.L210
	movl	%edi, %edx
	xorl	%eax, %eax
	vxorps	%xmm1, %xmm1, %xmm1
	shrl	$3, %edx
	movl	%edx, %ecx
	salq	$5, %rcx
	.p2align 4
	.p2align 3
.L196:
	vmovaps	guard_dyn_c(%rax), %ymm0
	vcmpltps	cond_dyn(%rax), %ymm1, %ymm2
	vcmpltps	guard_dyn_b(%rax), %ymm1, %ymm4
	vcmpltps	%ymm1, %ymm0, %ymm0
	vpand	%ymm2, %ymm0, %ymm3
	vpandn	%ymm2, %ymm0, %ymm0
	vpand	%ymm4, %ymm0, %ymm0
	vpxor	%ymm3, %ymm0, %ymm0
	vptest	%ymm0, %ymm0
	je	.L195
	vmovaps	value_dyn(%rax), %ymm2
	vmaskmovps	%ymm2, %ymm0, dst_dyn(%rax)
.L195:
	addq	$32, %rax
	cmpq	%rcx, %rax
	jne	.L196
	leal	0(,%rdx,8), %eax
	cmpl	%eax, %edi
	je	.L215
	movl	%eax, %edx
	vzeroupper
.L194:
	movl	%edi, %esi
	subl	%eax, %esi
	leal	-1(%rsi), %ecx
	cmpl	$2, %ecx
	jbe	.L197
	vmovaps	guard_dyn_c(,%rax,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	movl	%esi, %ecx
	vcmpltps	cond_dyn(,%rax,4), %xmm0, %xmm3
	shrl	$2, %ecx
	vcmpltps	%xmm0, %xmm1, %xmm1
	vcmpltps	guard_dyn_b(,%rax,4), %xmm0, %xmm0
	vpand	%xmm3, %xmm1, %xmm2
	vpandn	%xmm3, %xmm1, %xmm1
	vpand	%xmm0, %xmm1, %xmm1
	vpxor	%xmm1, %xmm2, %xmm0
	vptest	%xmm0, %xmm0
	je	.L198
	vmovaps	value_dyn(,%rax,4), %xmm1
	vmaskmovps	%xmm1, %xmm0, dst_dyn(,%rax,4)
.L198:
	leal	0(,%rcx,4), %eax
	cmpl	%eax, %esi
	je	.L216
	addl	%eax, %edx
.L197:
	movl	%edx, %eax
	vxorps	%xmm0, %xmm0, %xmm0
	vmovss	cond_dyn(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L199
	vmovss	guard_dyn_b(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L218
.L201:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L199:
	leal	1(%rdx), %eax
	cmpl	%eax, %edi
	jle	.L216
	vmovss	cond_dyn(,%rax,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L203
	vmovss	guard_dyn_b(,%rax,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L219
.L205:
	vmovss	value_dyn(,%rax,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rax,4)
.L203:
	addl	$2, %edx
	cmpl	%edx, %edi
	jle	.L216
	vmovss	cond_dyn(,%rdx,4), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L220
	vmovss	guard_dyn_b(,%rdx,4), %xmm1
	vcomiss	%xmm0, %xmm1
	jbe	.L221
.L208:
	vmovss	value_dyn(,%rdx,4), %xmm0
	vmovss	%xmm0, dst_dyn(,%rdx,4)
	ret
	.p2align 4,,10
	.p2align 3
.L215:
	vzeroupper
.L216:
	ret
	.p2align 4,,10
	.p2align 3
.L220:
	ret
	.p2align 4,,10
	.p2align 3
.L219:
	vcomiss	guard_dyn_c(,%rax,4), %xmm0
	jbe	.L203
	jmp	.L205
	.p2align 4,,10
	.p2align 3
.L218:
	vcomiss	guard_dyn_c(,%rax,4), %xmm0
	jbe	.L199
	jmp	.L201
.L210:
	xorl	%eax, %eax
	xorl	%edx, %edx
	jmp	.L194
.L221:
	vcomiss	guard_dyn_c(,%rdx,4), %xmm0
	ja	.L208
	ret
	.cfi_endproc
.LFE8:
	.size	bench_kcond_dynamic_mixed, .-bench_kcond_dynamic_mixed
	.p2align 4
	.globl	bench_kcond_odd
	.type	bench_kcond_odd, @function
bench_kcond_odd:
.LFB9:
	.cfi_startproc
	xorl	%eax, %eax
	vxorps	%xmm2, %xmm2, %xmm2
	.p2align 6
	.p2align 4
	.p2align 3
.L224:
	vcmpltps	cond_odd(%rax), %ymm2, %ymm0
	vptest	%ymm0, %ymm0
	je	.L223
	vmovaps	value_odd(%rax), %ymm1
	vmaskmovps	%ymm1, %ymm0, dst_odd(%rax)
.L223:
	addq	$32, %rax
	cmpq	$32768, %rax
	jne	.L224
	vmovss	cond_odd+32768(%rip), %xmm1
	vxorps	%xmm0, %xmm0, %xmm0
	vcomiss	%xmm0, %xmm1
	jbe	.L228
	vmovss	value_odd+32768(%rip), %xmm0
	vmovss	%xmm0, dst_odd+32768(%rip)
.L228:
	vzeroupper
	ret
	.cfi_endproc
.LFE9:
	.size	bench_kcond_odd, .-bench_kcond_odd
	.globl	dst_odd
	.bss
	.align 32
	.type	dst_odd, @object
	.size	dst_odd, 32772
dst_odd:
	.zero	32772
	.globl	value_odd
	.align 32
	.type	value_odd, @object
	.size	value_odd, 32772
value_odd:
	.zero	32772
	.globl	cond_odd
	.align 32
	.type	cond_odd, @object
	.size	cond_odd, 32772
cond_odd:
	.zero	32772
	.globl	guard_dyn_c
	.align 32
	.type	guard_dyn_c, @object
	.size	guard_dyn_c, 16384
guard_dyn_c:
	.zero	16384
	.globl	guard_dyn_b
	.align 32
	.type	guard_dyn_b, @object
	.size	guard_dyn_b, 16384
guard_dyn_b:
	.zero	16384
	.globl	dst_dyn
	.align 32
	.type	dst_dyn, @object
	.size	dst_dyn, 16384
dst_dyn:
	.zero	16384
	.globl	value_dyn
	.align 32
	.type	value_dyn, @object
	.size	value_dyn, 16384
value_dyn:
	.zero	16384
	.globl	cond_dyn
	.align 32
	.type	cond_dyn, @object
	.size	cond_dyn, 16384
cond_dyn:
	.zero	16384
	.globl	dst_c
	.align 32
	.type	dst_c, @object
	.size	dst_c, 262144
dst_c:
	.zero	262144
	.globl	value_c
	.align 32
	.type	value_c, @object
	.size	value_c, 262144
value_c:
	.zero	262144
	.globl	cond_c
	.align 32
	.type	cond_c, @object
	.size	cond_c, 262144
cond_c:
	.zero	262144
	.globl	old_dst
	.align 32
	.type	old_dst, @object
	.size	old_dst, 32768
old_dst:
	.zero	32768
	.globl	old_value
	.align 32
	.type	old_value, @object
	.size	old_value, 32768
old_value:
	.zero	32768
	.globl	old_cond
	.align 32
	.type	old_cond, @object
	.size	old_cond, 32768
old_cond:
	.zero	32768
	.globl	ch_dst
	.align 32
	.type	ch_dst, @object
	.size	ch_dst, 16384
ch_dst:
	.zero	16384
	.globl	ch_z
	.align 32
	.type	ch_z, @object
	.size	ch_z, 16384
ch_z:
	.zero	16384
	.globl	ch_y
	.align 32
	.type	ch_y, @object
	.size	ch_y, 16384
ch_y:
	.zero	16384
	.globl	ch_x
	.align 32
	.type	ch_x, @object
	.size	ch_x, 16384
ch_x:
	.zero	16384
	.globl	ch_b
	.align 32
	.type	ch_b, @object
	.size	ch_b, 16384
ch_b:
	.zero	16384
	.globl	ch_a
	.align 32
	.type	ch_a, @object
	.size	ch_a, 16384
ch_a:
	.zero	16384
	.globl	sel_dst
	.align 32
	.type	sel_dst, @object
	.size	sel_dst, 32768
sel_dst:
	.zero	32768
	.globl	sel_false
	.align 32
	.type	sel_false, @object
	.size	sel_false, 32768
sel_false:
	.zero	32768
	.globl	sel_true
	.align 32
	.type	sel_true, @object
	.size	sel_true, 32768
sel_true:
	.zero	32768
	.globl	sel_cond
	.align 32
	.type	sel_cond, @object
	.size	sel_cond, 32768
sel_cond:
	.zero	32768
	.globl	abs_dst
	.align 32
	.type	abs_dst, @object
	.size	abs_dst, 32768
abs_dst:
	.zero	32768
	.globl	abs_src
	.align 32
	.type	abs_src, @object
	.size	abs_src, 32768
abs_src:
	.zero	32768
	.section	.rodata.cst4,"aM",@progbits,4
	.align 4
.LC1:
	.long	-2147483648
	.ident	"GCC: (GNU) 16.2.0"
	.section	.note.GNU-stack,"",@progbits
