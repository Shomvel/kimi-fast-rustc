0000000000014900 <drv_fastrand::main>:
   14900:	push   rbx
   14901:	push   rbp
   14902:	push   r12
   14904:	push   r13
   14906:	push   r14
   14908:	push   r15
   1490a:	sub    rsp,0xb8
   14911:	xor    esi,esi
   14913:	mov    edx,0x400
   14918:	lea    rdi,[rsp+0x98]
   14920:	call   150e0 <<alloc::vec::Vec<u64> as alloc::vec::spec_from_iter::SpecFromIter<u64, core::ops::range::Range<u64>>>::from_iter>
   14925:	mov    r13,QWORD PTR [rsp+0x98]
   1492d:	mov    QWORD PTR [rsp+0x40],r13
   14932:	mov    r14,QWORD PTR [rsp+0xa0]
   1493a:	mov    r15,QWORD PTR [rsp+0xa8]
   14942:	mov    QWORD PTR [rsp+0x8],r15
   14947:	mov    QWORD PTR [rsp+0x80],0x0
   14953:	test   r15,r15
   14956:	seta   r9b
   1495a:	movzx  r9d,r9b
   1495e:	mov    QWORD PTR [rsp+0x38],r9
   14963:	cmp    r15,0x3ff
   1496a:	seta   r10b
   1496e:	movzx  r10d,r10b
   14972:	mov    QWORD PTR [rsp+0x10],r10
   14977:	movabs rsi,0x2d358dccaa6c78a5
   14981:	movabs rdi,0x8bb84b93962eacc9
   1498b:	mov    ebx,0xf4240
   14990:	xor    eax,eax
   14992:	xor    edx,edx
   14994:	or     r12,0xffffffffffffffff
   14998:	or     rcx,0xffffffffffffffff
   1499c:	cmp    rdx,rcx
   1499f:	seta   bpl
   149a3:	movzx  ebp,bpl
   149a7:	cmp    rax,r12
   149aa:	seta   al
   149ad:	movzx  eax,al
   149b0:	cmp    rdx,rcx
   149b3:	cmove  ebp,eax
   149b6:	movabs rcx,0x5a6b1b9954d8f14a
   149c0:	movabs rdx,0x123456789abcdef0
   149ca:	xor    eax,eax
   149cc:	mov    QWORD PTR [rsp+0x30],rax
   149d1:	cmp    eax,0x1f4
   149d6:	jge    14d02 <drv_fastrand::main+0x402>
   149dc:	inc    eax
   149de:	mov    QWORD PTR [rsp],rax
   149e2:	mov    r12d,0x1
   149e8:	cmp    r12,r15
   149eb:	jb     14ba4 <drv_fastrand::main+0x2a4>
   149f1:	xor    eax,eax
   149f3:	cmp    eax,0x7d0
   149f8:	jge    14b21 <drv_fastrand::main+0x221>
   149fe:	inc    eax
   14a00:	mov    QWORD PTR [rsp+0x20],rax
   14a05:	mov    r15,QWORD PTR [rsp+0x80]
   14a0d:	add    rdx,rsi
   14a10:	mov    QWORD PTR [rsp+0x18],rdx
   14a15:	mov    r13,rdx
   14a18:	xor    r13,rdi
   14a1b:	mov    rax,rdx
   14a1e:	mov    r11,r13
   14a21:	mul    r11
   14a24:	mov    r13,rax
   14a27:	xor    r13,rdx
   14a2a:	mov    rax,rbx
   14a2d:	mov    r11,r13
   14a30:	mul    r11
   14a33:	imul   r13,r13,0xf4240
   14a3a:	cmp    r13,0xf4240
   14a41:	jb     14a4d <drv_fastrand::main+0x14d>
   14a43:	mov    r13,QWORD PTR [rsp+0x18]
   14a48:	jmp    14aca <drv_fastrand::main+0x1ca>
   14a4d:	cmp    r13,0x86ac0
   14a54:	jae    14a43 <drv_fastrand::main+0x143>
   14a56:	mov    r13,QWORD PTR [rsp+0x18]
   14a5b:	nop    DWORD PTR [rax+rax*1+0x0]
   14a60:	lea    rax,[r13+rsi*1+0x0]
   14a65:	mov    QWORD PTR [rsp+0x18],rax
   14a6a:	mov    r12,rax
   14a6d:	xor    r12,rdi
   14a70:	mov    r11,r12
   14a73:	mul    r11
   14a76:	mov    r12,rax
   14a79:	xor    r12,rdx
   14a7c:	mov    rax,rbx
   14a7f:	mov    r11,r12
   14a82:	mul    r11
   14a85:	imul   r12,r12,0xf4240
   14a8c:	cmp    r12,0x86ac0
   14a93:	jb     14a97 <drv_fastrand::main+0x197>
   14a95:	jmp    14a43 <drv_fastrand::main+0x143>
   14a97:	add    r13,rcx
   14a9a:	mov    rdx,r13
   14a9d:	xor    rdx,rdi
   14aa0:	mov    rax,r13
   14aa3:	mov    r11,rdx
   14aa6:	mul    r11
   14aa9:	mov    r12,rax
   14aac:	xor    r12,rdx
   14aaf:	mov    rax,rbx
   14ab2:	mov    r11,r12
   14ab5:	mul    r11
   14ab8:	imul   r12,r12,0xf4240
   14abf:	cmp    r12,0x86ac0
   14ac6:	jae    14aca <drv_fastrand::main+0x1ca>
   14ac8:	jmp    14a60 <drv_fastrand::main+0x160>
   14aca:	add    r15,rdx
   14acd:	mov    QWORD PTR [rsp+0x80],r15
   14ad5:	test   ebp,ebp
   14ad7:	jne    14b1a <drv_fastrand::main+0x21a>
   14ad9:	lea    rax,[r13+rsi*1+0x0]
   14ade:	mov    rdx,rax
   14ae1:	xor    rdx,rdi
   14ae4:	mov    r11,rdx
   14ae7:	mul    r11
   14aea:	mov    r12,rax
   14aed:	xor    r12,rdx
   14af0:	add    r13,rcx
   14af3:	mov    rdx,r13
   14af6:	xor    rdx,rdi
   14af9:	mov    rax,r13
   14afc:	mov    r11,rdx
   14aff:	mul    r11
   14b02:	add    r15,r12
   14b05:	mov    QWORD PTR [rsp+0x80],r15
   14b0d:	mov    rax,QWORD PTR [rsp+0x20]
   14b12:	mov    rdx,r13
   14b15:	jmp    149f3 <drv_fastrand::main+0xf3>
   14b1a:	mov    r15,QWORD PTR [rsp+0x8]
   14b1f:	jmp    14b8b <drv_fastrand::main+0x28b>
   14b21:	mov    rax,QWORD PTR [rsp+0x80]
   14b29:	imul   rax,rax,0x1f
   14b2d:	test   r9d,r9d
   14b30:	je     14b61 <drv_fastrand::main+0x261>
   14b32:	mov    r12,QWORD PTR [r14]
   14b35:	test   r10d,r10d
   14b38:	je     14b5a <drv_fastrand::main+0x25a>
   14b3a:	xor    r12,QWORD PTR [r14+0x1ff8]
   14b41:	add    rax,r12
   14b44:	mov    QWORD PTR [rsp+0x80],rax
   14b4c:	mov    rax,QWORD PTR [rsp]
   14b50:	mov    r15,QWORD PTR [rsp+0x8]
   14b55:	jmp    149d1 <drv_fastrand::main+0xd1>
   14b5a:	mov    r15,QWORD PTR [rsp+0x8]
   14b5f:	jmp    14b77 <drv_fastrand::main+0x277>
   14b61:	xor    edi,edi
   14b63:	lea    rdx,[rip+0x406be]        # 55228 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc146>
   14b6a:	mov    r15,QWORD PTR [rsp+0x8]
   14b6f:	mov    rsi,r15
   14b72:	call   5369f <core::panicking::panic_bounds_check>
   14b77:	lea    rdx,[rip+0x406c2]        # 55240 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc147>
   14b7e:	mov    edi,0x3ff
   14b83:	mov    rsi,r15
   14b86:	call   5369f <core::panicking::panic_bounds_check>
   14b8b:	lea    rax,[rsp+0x70]
   14b90:	lea    rdi,[rsp+0x78]
   14b95:	mov    QWORD PTR [rsp+0x78],rax
   14b9a:	call   14746 <<fastrand::Rng>::u128::<core::ops::range::RangeFull>::{closure#0}>
   14b9f:	jmp    14c8a <drv_fastrand::main+0x38a>
   14ba4:	lea    r9,[r12+0x1]
   14ba9:	mov    QWORD PTR [rsp+0x18],r9
   14bae:	cmp    r12,0xffffffffffffffff
   14bb2:	je     14c9d <drv_fastrand::main+0x39d>
   14bb8:	lea    r13,[r12+0x1]
   14bbd:	lea    rax,[rdx+rsi*1]
   14bc1:	mov    QWORD PTR [rsp+0x28],rax
   14bc6:	mov    r8,rax
   14bc9:	xor    r8,rdi
   14bcc:	mov    r11,r8
   14bcf:	mul    r11
   14bd2:	mov    r8,rax
   14bd5:	xor    r8,rdx
   14bd8:	mov    rax,r8
   14bdb:	mov    r11,r13
   14bde:	mul    r11
   14be1:	imul   r8,r13
   14be5:	cmp    r8,r13
   14be8:	jb     14bf4 <drv_fastrand::main+0x2f4>
   14bea:	mov    r8,QWORD PTR [rsp+0x28]
   14bef:	jmp    14cb3 <drv_fastrand::main+0x3b3>
   14bf4:	mov    rax,r13
   14bf7:	neg    rax
   14bfa:	test   r13,r13
   14bfd:	je     14c8a <drv_fastrand::main+0x38a>
   14c03:	mov    QWORD PTR [rsp+0x20],rdx
   14c08:	mov    r11,r13
   14c0b:	xor    edx,edx
   14c0d:	div    r11
   14c10:	mov    r10,rdx
   14c13:	cmp    r8,r10
   14c16:	jae    14c80 <drv_fastrand::main+0x380>
   14c18:	mov    r8,QWORD PTR [rsp+0x28]
   14c1d:	nop    DWORD PTR [rax]
   14c20:	lea    rax,[r8+rsi*1]
   14c24:	mov    QWORD PTR [rsp+0x20],rax
   14c29:	mov    r9,rax
   14c2c:	xor    r9,rdi
   14c2f:	mov    r11,r9
   14c32:	mul    r11
   14c35:	mov    r9,rax
   14c38:	xor    r9,rdx
   14c3b:	mov    rax,r13
   14c3e:	mov    r11,r9
   14c41:	mul    r11
   14c44:	imul   r9,r13
   14c48:	cmp    r9,r10
   14c4b:	jb     14c54 <drv_fastrand::main+0x354>
   14c4d:	mov    r8,QWORD PTR [rsp+0x20]
   14c52:	jmp    14cb3 <drv_fastrand::main+0x3b3>
   14c54:	add    r8,rcx
   14c57:	mov    rdx,r8
   14c5a:	xor    rdx,rdi
   14c5d:	mov    rax,r8
   14c60:	mov    r11,rdx
   14c63:	mul    r11
   14c66:	mov    r9,rax
   14c69:	xor    r9,rdx
   14c6c:	mov    rax,r13
   14c6f:	mov    r11,r9
   14c72:	mul    r11
   14c75:	imul   r9,r13
   14c79:	cmp    r9,r10
   14c7c:	jae    14cb3 <drv_fastrand::main+0x3b3>
   14c7e:	jmp    14c20 <drv_fastrand::main+0x320>
   14c80:	mov    rdx,QWORD PTR [rsp+0x20]
   14c85:	jmp    14bea <drv_fastrand::main+0x2ea>
   14c8a:	lea    rdi,[rip+0x405c7]        # 55258 <.Lkfrc_7c863adae1d48538__RNvMs_Cs9XRx9CAWMXU_8fastrandNtB4_3Rng11gen_mod_u64_alloc148>
   14c91:	call   53620 <core::panicking::panic_const::panic_const_rem_by_zero>
   14c96:	mov    rdi,QWORD PTR [rsp+0x30]
   14c9b:	jmp    14cf1 <drv_fastrand::main+0x3f1>
   14c9d:	lea    r8,[rdx+rsi*1]
   14ca1:	mov    rdx,r8
   14ca4:	xor    rdx,rdi
   14ca7:	mov    rax,r8
   14caa:	mov    r11,rdx
   14cad:	mul    r11
   14cb0:	xor    rdx,rax
   14cb3:	cmp    rdx,r15
   14cb6:	jae    14cee <drv_fastrand::main+0x3ee>
   14cb8:	mov    rax,QWORD PTR [r14+r12*8]
   14cbc:	mov    QWORD PTR [rsp+0x50],rax
   14cc1:	mov    rax,QWORD PTR [r14+rdx*8]
   14cc5:	mov    QWORD PTR [r14+r12*8],rax
   14cc9:	mov    rax,QWORD PTR [rsp+0x50]
   14cce:	mov    QWORD PTR [r14+rdx*8],rax
   14cd2:	mov    QWORD PTR [rsp+0x30],rdx
   14cd7:	mov    rdx,r8
   14cda:	mov    r10,QWORD PTR [rsp+0x10]
   14cdf:	mov    r12,QWORD PTR [rsp+0x18]
   14ce4:	mov    r9,QWORD PTR [rsp+0x38]
   14ce9:	jmp    149e8 <drv_fastrand::main+0xe8>
   14cee:	mov    rdi,rdx
   14cf1:	lea    rdx,[rip+0x40500]        # 551f8 <.Lkfrc_7c863adae1d48538__RINvMs0_Cs9XRx9CAWMXU_8fastrandNtB6_3Rng7shuffleyECsaGQ5pdgqW8e_12drv_fastrand_alloc141>
   14cf8:	mov    rsi,r15
   14cfb:	call   5369f <core::panicking::panic_bounds_check>
   14d00:	ud2
   14d02:	lea    rax,[rip+0x3baf7]        # 50800 <core::fmt::num::<impl core::fmt::LowerHex for u64>::fmt>
   14d09:	lea    rsi,[rsp+0x88]
   14d11:	lea    rcx,[rsp+0x80]
   14d19:	mov    QWORD PTR [rsp+0x88],rcx
   14d21:	mov    QWORD PTR [rsp+0x90],rax
   14d29:	lea    rdi,[rip+0xffffffffffff029b]        # 4fcb <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc1>
   14d30:	call   21080 <std::io::stdio::_print>
   14d35:	mov    r13,QWORD PTR [rsp+0x40]
   14d3a:	test   r13,r13
   14d3d:	jne    14d43 <drv_fastrand::main+0x443>
   14d3f:	xor    edx,edx
   14d41:	jmp    14d56 <drv_fastrand::main+0x456>
   14d43:	shl    r13,0x3
   14d47:	mov    edx,0x8
   14d4c:	mov    QWORD PTR [rsp+0x58],r14
   14d51:	mov    QWORD PTR [rsp+0x68],r13
   14d56:	mov    rdi,QWORD PTR [rsp+0x58]
   14d5b:	mov    rsi,QWORD PTR [rsp+0x68]
   14d60:	test   rdx,rdx
   14d63:	je     14d6f <drv_fastrand::main+0x46f>
   14d65:	test   rsi,rsi
   14d68:	je     14d6f <drv_fastrand::main+0x46f>
   14d6a:	call   15640 <__rustc::__rust_dealloc>
   14d6f:	add    rsp,0xb8
   14d76:	pop    r15
   14d78:	pop    r14
   14d7a:	pop    r13
   14d7c:	pop    r12
   14d7e:	pop    rbp
   14d7f:	pop    rbx
   14d80:	ret
   14d81:	int3
   14d82:	int3
   14d83:	int3
   14d84:	int3
   14d85:	int3
   14d86:	int3
   14d87:	int3
   14d88:	int3
   14d89:	int3
   14d8a:	int3
   14d8b:	int3
   14d8c:	int3
   14d8d:	int3
   14d8e:	int3
   14d8f:	int3
