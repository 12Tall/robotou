// Self-contained x86-64 scalar math. Both the entry and all RIP-relative
// constants lie inside the copied payload. No external code or data.
// EDI = elementary::Op, RSI and RDX = binary64 bits, RAX = result bits.
// Preserve R8..R11 as well as the SysV callee-saved registers for JX locals.
// Each path leaves the x87 stack empty. Use extended precision until the
// final store, including for binary64 subnormal inputs and results.
.pushsection .text.jx_elementary,"ax",@progbits
.balign 16
.global jx_elementary
.hidden jx_elementary
jx_elementary:
.long .Lmath_end - .Lmath_entry
.global jx_elementary_eval
.hidden jx_elementary_eval
.type jx_elementary_eval,@function
jx_elementary_eval:
.Lmath_entry:
    sub rsp, 24
    mov [rsp], rsi
    mov [rsp+8], rdx
    mov rax, rsi
    btr rax, 63
    mov [rsp+16], rax
    cmp edi, 2
    jbe .Lmath_trig
    cmp edi, 4
    jbe .Lmath_inverse
    cmp edi, 6
    jbe .Lmath_atan
    cmp edi, 9
    jbe .Lmath_exp

    // log, log2, log10, log1p, ln. Never round 1+x to binary64.
    cmp edi, 11
    je .Lmath_base2
    cmp edi, 12
    je .Lmath_base10
    fldln2
    fld qword ptr [rsp]
    cmp edi, 13
    jne .Lmath_log
    mov rcx, 0x3fd0000000000000
    cmp rax, rcx
    ja .Lmath_plus_one
    // |x| <= 1/4 lies inside the FYL2XP1 interval on both sides.
    fyl2xp1
    jmp .Lmath_store
.Lmath_plus_one:
    fld1
    faddp
    jmp .Lmath_log
.Lmath_base10:
    fldlg2
    jmp .Lmath_argument
.Lmath_base2:
    fld1
.Lmath_argument:
    fld qword ptr [rsp]
.Lmath_log:
    fyl2x
    jmp .Lmath_store

.Lmath_inverse:
    // sqrt((1-x)*(1+x)) avoids cancellation in 1-x*x near the endpoints.
    // Outside [-1,1], the negative radicand produces NaN.
    fld1
    fsub qword ptr [rsp]
    fld1
    fadd qword ptr [rsp]
    fmulp
    fsqrt
    fld qword ptr [rsp]
    cmp edi, 4
    je .Lmath_angle
    fxch st(1)
    jmp .Lmath_angle
.Lmath_atan:
    // atan2(y,x) expects the vertical coordinate first. FPATAN handles
    // signed zero axes and infinite coordinates without forming y/x.
    fld qword ptr [rsp]
    cmp edi, 6
    je .Lmath_horizontal
    fld1
    jmp .Lmath_angle
.Lmath_horizontal:
    fld qword ptr [rsp+8]
.Lmath_angle:
    fpatan
    jmp .Lmath_store

.Lmath_exp:
    // Beyond this cutoff exp2 still has a negative subnormal tail down
    // to -1075. Only saturate at |x| >= 2048, before any scaling.
    mov rcx, 0x40a0000000000000
    cmp rax, rcx
    jae .Lmath_exp_extreme
    fld qword ptr [rsp]
    cmp edi, 8
    je .Lmath_pow2
    fldl2e
    fmulp
    cmp edi, 9
    jne .Lmath_pow2
    mov rcx, 0x3fe0000000000000
    cmp rax, rcx
    ja .Lmath_pow2
    // expm1 near zero, including -0, never adds and subtracts one.
    f2xm1
    jmp .Lmath_store
.Lmath_pow2:
    // t = n+r, n nearest integer. F2XM1 sees |r| <= 1/2.
    fld st(0)
    frndint
    fxch st(1)
    fsub st(0), st(1)
    f2xm1
    fld1
    faddp
    fscale
    fstp st(1)
    cmp edi, 9
    jne .Lmath_store
    fld1
    fsubp
    jmp .Lmath_store
.Lmath_exp_extreme:
    mov rcx, 0x7ff0000000000000
    cmp rax, rcx
    ja .Lmath_nan
    mov rax, rcx
    test rsi, rsi
    jns .Lmath_return
    xor eax, eax
    cmp edi, 9
    jne .Lmath_return
    mov rax, 0xbff0000000000000
    jmp .Lmath_return

.Lmath_trig:
    mov rcx, 0x7ff0000000000000
    cmp rax, rcx
    jae .Lmath_nan
    mov rcx, 0x3fe0000000000000
    cmp rax, rcx
    jae .Lmath_reduce
    xor ecx, ecx
    fld qword ptr [rsp+16]
    jmp .Lmath_quadrant

.Lmath_reduce:
    // Payne-Hanek reduction. For |x| = M * 2^(e-52), multiply the exact
    // 53-bit M by floor(2^1280 * 2/pi). Even at e=1023 the truncation
    // error in turns of pi/2 is below 2^-256. Never subtract a large
    // floating-point multiple of pi/2 from the original argument.
    push r8
    push r9
    push r10
    push r11
    sub rsp, 176
    mov r11, rax
    shr r11, 52
    mov r8, 0x000fffffffffffff
    and r8, rax
    bts r8, 52
    lea r9, [rip+.Lmath_two_over_pi]
    xor r10d, r10d
    xor ecx, ecx
.Lmath_product:
    mov rax, r8
    mul qword ptr [r9+rcx*8]
    add rax, r10
    adc rdx, 0
    mov [rsp+rcx*8], rax
    mov r10, rdx
    inc ecx
    cmp ecx, 20
    jb .Lmath_product
    mov [rsp+160], r10
    mov qword ptr [rsp+168], 0

    // S = 1280 + 52 + 1023 - biased exponent. Extract bits S..S+1
    // (quadrant) and S-192..S-1 (fraction) across limb boundaries.
    mov ecx, 2355
    sub ecx, r11d
    mov eax, ecx
    shr eax, 6
    lea r9, [rsp+rax*8]
    mov r8, [r9-24]
    mov r10, [r9-16]
    mov r11, [r9-8]
    mov rax, [r9]
    mov rdx, [r9+8]
    shrd r8, r10, cl
    shrd r10, r11, cl
    shrd r11, rax, cl
    shrd rax, rdx, cl
    mov edx, eax
    and edx, 3

    // Center on the nearest quadrant. Negate in integer space for a
    // negative remainder, so a value just below one retains its low bits.
    test r11, r11
    jns .Lmath_magnitude
    inc edx
    or edx, 8
    not r8
    not r10
    not r11
    add r8, 1
    adc r10, 0
    adc r11, 0
.Lmath_magnitude:
    mov [rsp], r8
    mov [rsp+8], r10
    mov [rsp+16], r11
    fldz
    mov ecx, 2
.Lmath_fraction:
    fmul qword ptr [rip+.Lmath_radix]
    fild qword ptr [rsp+rcx*8]
    cmp qword ptr [rsp+rcx*8], 0
    jns .Lmath_unsigned
    fadd qword ptr [rip+.Lmath_radix]
.Lmath_unsigned:
    faddp
    dec ecx
    jns .Lmath_fraction
    fldpi
    fmulp
    fmul qword ptr [rip+.Lmath_scale]
    test edx, 8
    jz .Lmath_positive
    fchs
.Lmath_positive:
    mov ecx, edx
    add rsp, 176
    pop r11
    pop r10
    pop r9
    pop r8

.Lmath_quadrant:
    // Only reduced angles in [-pi/4, pi/4] reach the trig instructions.
    cmp edi, 2
    je .Lmath_tan
    add ecx, edi
    test ecx, 1
    jnz .Lmath_cos
    fsin
    jmp .Lmath_sign
.Lmath_cos:
    fcos
.Lmath_sign:
    test ecx, 2
    jz .Lmath_parity
    fchs
    jmp .Lmath_parity
.Lmath_tan:
    fptan
    test ecx, 1
    jnz .Lmath_cot
    fstp st(0)
    jmp .Lmath_parity
.Lmath_cot:
    // FPTAN left 1 above tan(r). Odd quadrants need -1/tan(r).
    fdiv st(0), st(1)
    fstp st(1)
    fchs
.Lmath_parity:
    cmp edi, 1
    je .Lmath_store
    test rsi, rsi
    jns .Lmath_store
    fchs
.Lmath_store:
    fstp qword ptr [rsp]
    mov rax, [rsp]
    jmp .Lmath_return
.Lmath_nan:
    mov rax, 0x7ff8000000000000
.Lmath_return:
    add rsp, 24
    ret
.size jx_elementary_eval, . - jx_elementary_eval
.Lmath_radix:
    .quad 0x43f0000000000000 // 2^64
.Lmath_scale:
    .quad 0x33e0000000000000 // 2^-193
.Lmath_two_over_pi:
    // Least significant limb first. Regenerate with tools/math_reference.py.
    .quad 0xf0cfbc209af4361d
    .quad 0x56033046fc7b6bab
    .quad 0x6bfb5fb11f8d5d08
    .quad 0x3d0739f78a5292ea
    .quad 0x7527bac7ebe5f17b
    .quad 0x4f463f669e5fea2d
    .quad 0x6d367ecf27cb09b7
    .quad 0xef2f118b5a0a6d1f
    .quad 0x1ff897ffde05980f
    .quad 0x9c845f8bbdf9283b
    .quad 0x3991d639835339f4
    .quad 0xe99c7026b45f7e41
    .quad 0xe88235f52ebb4484
    .quad 0xfe1deb1cb129a73e
    .quad 0x06492eea09d1921c
    .quad 0xb7246e3a424dd2e0
    .quad 0xfe5163abdebbc561
    .quad 0xdb6295993c439041
    .quad 0xfc2757d1f534ddc0
    .quad 0xa2f9836e4e441529
.Lmath_end:
.org jx_elementary + 2048
.popsection
