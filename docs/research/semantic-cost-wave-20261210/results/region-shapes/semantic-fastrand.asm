0000000000014746 <<fastrand::Rng>::u128::<core::ops::range::RangeFull>::{closure#0}>:
   14746:	push   %rbp
   14747:	mov    %rsp,%rbp
   1474a:	sub    $0x148,%rsp
   14751:	push   %rbx
   14752:	push   %r12
   14754:	push   %r13
   14756:	push   %r14
   14758:	push   %r15
   1475a:	mov    %rdi,-0x78(%rbp)
   1475e:	mov    -0x78(%rbp),%r10
   14762:	mov    (%r10),%rbx
   14765:	mov    %rbx,%rdi
   14768:	mov    %rbx,-0x80(%rbp)
   1476c:	call   14dd0 <<core::ops::range::RangeFull as core::ops::range::RangeBounds<u128>>::start_bound>
   14771:	mov    %rax,%r10
   14774:	mov    %rdx,%rbx
   14777:	mov    %r10,-0x30(%rbp)
   1477b:	mov    %rbx,-0x28(%rbp)
   1477f:	mov    -0x78(%rbp),%r12
   14783:	mov    (%r12),%r13
   14787:	mov    %r13,%rdi
   1478a:	mov    %r10,-0x88(%rbp)
   14791:	mov    %rbx,-0x90(%rbp)
   14798:	mov    %r13,-0x98(%rbp)
   1479f:	call   14dd0 <<core::ops::range::RangeFull as core::ops::range::RangeBounds<u128>>::start_bound>
   147a4:	mov    %rax,%r10
   147a7:	mov    %rdx,%rbx
   147aa:	mov    %r10,-0x40(%rbp)
   147ae:	mov    %rbx,-0x38(%rbp)
   147b2:	lea    -0x50(%rbp),%r12
   147b6:	lea    -0x30(%rbp),%r13
   147ba:	mov    %r12,%rdi
   147bd:	mov    %r13,%rsi
   147c0:	mov    %r10,-0xa0(%rbp)
   147c7:	mov    %rbx,-0xa8(%rbp)
   147ce:	mov    %r12,-0xb0(%rbp)
   147d5:	mov    %r13,-0xb8(%rbp)
   147dc:	call   146f0 <<core::fmt::rt::Argument>::new_debug::<core::ops::range::Bound<&u128>>>
   147e1:	mov    %rax,%r10
   147e4:	lea    -0x60(%rbp),%rbx
   147e8:	lea    -0x40(%rbp),%r12
   147ec:	mov    %rbx,%rdi
   147ef:	mov    %r12,%rsi
   147f2:	mov    %r10,-0xc0(%rbp)
   147f9:	mov    %rbx,-0xc8(%rbp)
   14800:	mov    %r12,-0xd0(%rbp)
   14807:	call   146f0 <<core::fmt::rt::Argument>::new_debug::<core::ops::range::Bound<&u128>>>
   1480c:	mov    %rax,%r10
   1480f:	mov    -0x50(%rbp),%rbx
   14813:	mov    %rbx,-0x20(%rbp)
   14817:	mov    -0x48(%rbp),%r12
   1481b:	mov    %r12,-0x18(%rbp)
   1481f:	mov    -0x60(%rbp),%r13
   14823:	mov    %r13,-0x10(%rbp)
   14827:	mov    -0x58(%rbp),%r14
   1482b:	mov    %r14,-0x8(%rbp)
   1482f:	lea    -0x20(%rbp),%r15
   14833:	mov    %r10,-0xd8(%rbp)
   1483a:	lea    -0xf8c8(%rip),%r10        # 4f79 <.Lkfrc_7c863adae1d48538__RNCINvMs0_Cs9XRx9CAWMXU_8fastrandNtB8_3Rng4u128NtNtNtCs8nPosuWgJFh_4core3ops5range9RangeFullE0CsaGQ5pdgqW8e_12drv_fastrand_alloc118>
   14841:	mov    %r10,%rdi
   14844:	mov    %r15,%rsi
   14847:	mov    %r10,-0x108(%rbp)
   1484e:	mov    %rbx,-0xe0(%rbp)
   14855:	mov    %r12,-0xe8(%rbp)
   1485c:	mov    %r13,-0xf0(%rbp)
   14863:	mov    %r14,-0xf8(%rbp)
   1486a:	mov    %r15,-0x100(%rbp)
   14871:	call   1472c <<core::fmt::Arguments>::new::<20, 2>>
   14876:	mov    %rax,%r10
   14879:	mov    %rdx,%rbx
   1487c:	mov    %r10,-0x70(%rbp)
   14880:	mov    %rbx,-0x68(%rbp)
   14884:	mov    -0x70(%rbp),%r12
   14888:	mov    -0x68(%rbp),%r13
   1488c:	lea    0x4097d(%rip),%r14        # 55210 <.Lkfrc_7c863adae1d48538__RNCINvMs0_Cs9XRx9CAWMXU_8fastrandNtB8_3Rng4u128NtNtNtCs8nPosuWgJFh_4core3ops5range9RangeFullE0CsaGQ5pdgqW8e_12drv_fastrand_alloc143>
   14893:	mov    %r12,%rdi
   14896:	mov    %r13,%rsi
   14899:	mov    %r14,%rdx
   1489c:	mov    %r10,-0x110(%rbp)
   148a3:	mov    %rbx,-0x118(%rbp)
   148aa:	mov    %r12,-0x120(%rbp)
   148b1:	mov    %r13,-0x128(%rbp)
   148b8:	mov    %r14,-0x130(%rbp)
   148bf:	call   53860 <core::panicking::panic_fmt>
   148c4:	mov    %rax,%r10
   148c7:	mov    %r10,-0x138(%rbp)
   148ce:	int3
   148cf:	int3
   148d0:	int3
   148d1:	int3
   148d2:	int3
   148d3:	int3
   148d4:	int3
   148d5:	int3
   148d6:	int3
   148d7:	int3
   148d8:	int3
   148d9:	int3
   148da:	int3
   148db:	int3
   148dc:	int3
   148dd:	int3
   148de:	int3
   148df:	int3
   148e0:	int3
   148e1:	int3
   148e2:	int3
   148e3:	int3
   148e4:	int3
   148e5:	int3
   148e6:	int3
   148e7:	int3
   148e8:	int3
   148e9:	int3
   148ea:	int3
   148eb:	int3
   148ec:	int3
   148ed:	int3
   148ee:	int3
   148ef:	int3
   148f0:	int3
   148f1:	int3
   148f2:	int3
   148f3:	int3
   148f4:	int3
   148f5:	int3
   148f6:	int3
   148f7:	int3
   148f8:	int3
   148f9:	int3
   148fa:	int3
   148fb:	int3
   148fc:	int3
   148fd:	int3
   148fe:	int3
   148ff:	int3

0000000000014900 <drv_fastrand::main>:
   14900:	push   %rbx
   14901:	push   %rbp
   14902:	push   %r12
   14904:	push   %r13
   14906:	push   %r14
   14908:	push   %r15
   1490a:	sub    $0xb8,%rsp
   14911:	xor    %esi,%esi
   14913:	mov    $0x400,%edx
   14918:	lea    0x98(%rsp),%rdi
   14920:	call   150e0 <<alloc::vec::Vec<u64> as alloc::vec::spec_from_iter::SpecFromIter<u64, core::ops::range::Range<u64>>>::from_iter>
   14925:	mov    0x98(%rsp),%r13
   1492d:	mov    %r13,0x40(%rsp)
   14932:	mov    0xa0(%rsp),%r14
   1493a:	mov    0xa8(%rsp),%r15
   14942:	mov    %r15,0x8(%rsp)
   14947:	movq   $0x0,0x80(%rsp)
   14953:	test   %r15,%r15
   14956:	seta   %r9b
   1495a:	movzbl %r9b,%r9d
   1495e:	mov    %r9,0x38(%rsp)
   14963:	cmp    $0x3ff,%r15
   1496a:	seta   %r10b
   1496e:	movzbl %r10b,%r10d
   14972:	mov    %r10,0x10(%rsp)
   14977:	movabs $0x2d358dccaa6c78a5,%rsi
   14981:	movabs $0x8bb84b93962eacc9,%rdi
   1498b:	mov    $0xf4240,%ebx
   14990:	xor    %eax,%eax
   14992:	xor    %edx,%edx
   14994:	or     $0xffffffffffffffff,%r12
   14998:	or     $0xffffffffffffffff,%rcx
   1499c:	cmp    %rcx,%rdx
   1499f:	seta   %bpl
   149a3:	movzbl %bpl,%ebp
   149a7:	cmp    %r12,%rax
   149aa:	seta   %al
   149ad:	movzbl %al,%eax
   149b0:	cmp    %rcx,%rdx
   149b3:	cmove  %eax,%ebp
   149b6:	movabs $0x5a6b1b9954d8f14a,%rcx
   149c0:	movabs $0x123456789abcdef0,%rdx
   149ca:	xor    %eax,%eax
   149cc:	mov    %rax,0x30(%rsp)
   149d1:	cmp    $0x1f4,%eax
   149d6:	jge    14d02 <drv_fastrand::main+0x402>
   149dc:	inc    %eax
   149de:	mov    %rax,(%rsp)
   149e2:	mov    $0x1,%r12d
   149e8:	cmp    %r15,%r12
   149eb:	jb     14ba4 <drv_fastrand::main+0x2a4>
   149f1:	xor    %eax,%eax
   149f3:	cmp    $0x7d0,%eax
   149f8:	jge    14b21 <drv_fastrand::main+0x221>
   149fe:	inc    %eax
   14a00:	mov    %rax,0x20(%rsp)
   14a05:	mov    0x80(%rsp),%r15
   14a0d:	add    %rsi,%rdx
   14a10:	mov    %rdx,0x18(%rsp)
   14a15:	mov    %rdx,%r13
   14a18:	xor    %rdi,%r13
   14a1b:	mov    %rdx,%rax
   14a1e:	mov    %r13,%r11
   14a21:	mul    %r11
   14a24:	mov    %rax,%r13
   14a27:	xor    %rdx,%r13
   14a2a:	mov    %rbx,%rax
   14a2d:	mov    %r13,%r11
   14a30:	mul    %r11
   14a33:	imul   $0xf4240,%r13,%r13
   14a3a:	cmp    $0xf4240,%r13
   14a41:	jb     14a4d <drv_fastrand::main+0x14d>
   14a43:	mov    0x18(%rsp),%r13
   14a48:	jmp    14aca <drv_fastrand::main+0x1ca>
   14a4d:	cmp    $0x86ac0,%r13
   14a54:	jae    14a43 <drv_fastrand::main+0x143>
   14a56:	mov    0x18(%rsp),%r13
   14a5b:	nopl   0x0(%rax,%rax,1)
   14a60:	lea    0x0(%r13,%rsi,1),%rax
   14a65:	mov    %rax,0x18(%rsp)
   14a6a:	mov    %rax,%r12
   14a6d:	xor    %rdi,%r12
   14a70:	mov    %r12,%r11
   14a73:	mul    %r11
   14a76:	mov    %rax,%r12
   14a79:	xor    %rdx,%r12
   14a7c:	mov    %rbx,%rax
   14a7f:	mov    %r12,%r11
   14a82:	mul    %r11
   14a85:	imul   $0xf4240,%r12,%r12
   14a8c:	cmp    $0x86ac0,%r12
   14a93:	jb     14a97 <drv_fastrand::main+0x197>
   14a95:	jmp    14a43 <drv_fastrand::main+0x143>
   14a97:	add    %rcx,%r13
   14a9a:	mov    %r13,%rdx
   14a9d:	xor    %rdi,%rdx
   14aa0:	mov    %r13,%rax
   14aa3:	mov    %rdx,%r11
   14aa6:	mul    %r11
   14aa9:	mov    %rax,%r12
   14aac:	xor    %rdx,%r12
   14aaf:	mov    %rbx,%rax
   14ab2:	mov    %r12,%r11
   14ab5:	mul    %r11
   14ab8:	imul   $0xf4240,%r12,%r12
   14abf:	cmp    $0x86ac0,%r12
   14ac6:	jae    14aca <drv_fastrand::main+0x1ca>
   14ac8:	jmp    14a60 <drv_fastrand::main+0x160>
   14aca:	add    %rdx,%r15
   14acd:	mov    %r15,0x80(%rsp)
   14ad5:	test   %ebp,%ebp
   14ad7:	jne    14b1a <drv_fastrand::main+0x21a>
   14ad9:	lea    0x0(%r13,%rsi,1),%rax
   14ade:	mov    %rax,%rdx
   14ae1:	xor    %rdi,%rdx
   14ae4:	mov    %rdx,%r11
   14ae7:	mul    %r11
   14aea:	mov    %rax,%r12
   14aed:	xor    %rdx,%r12
   14af0:	add    %rcx,%r13
   14af3:	mov    %r13,%rdx
   14af6:	xor    %rdi,%rdx
   14af9:	mov    %r13,%rax
   14afc:	mov    %rdx,%r11
   14aff:	mul    %r11
   14b02:	add    %r12,%r15
   14b05:	mov    %r15,0x80(%rsp)
   14b0d:	mov    0x20(%rsp),%rax
   14b12:	mov    %r13,%rdx
   14b15:	jmp    149f3 <drv_fastrand::main+0xf3>
   14b1a:	mov    0x8(%rsp),%r15
   14b1f:	jmp    14b8b <drv_fastrand::main+0x28b>
   14b21:	mov    0x80(%rsp),%rax
   14b29:	imul   $0x1f,%rax,%rax
   14b2d:	test   %r9d,%r9d
   14b30:	je     14b61 <drv_fastrand::main+0x261>
   14b32:	mov    (%r14),%r12
   14b35:	test   %r10d,%r10d
   14b38:	je     14b5a <drv_fastrand::main+0x25a>
   14b3a:	xor    0x1ff8(%r14),%r12
   14b41:	add    %r12,%rax
   14b44:	mov    %rax,0x80(%rsp)
   14b4c:	mov    (%rsp),%rax
   14b50:	mov    0x8(%rsp),%r15
   14b55:	jmp    149d1 <drv_fastrand::main+0xd1>
   14b5a:	mov    0x8(%rsp),%r15
   14b5f:	jmp    14b77 <drv_fastrand::main+0x277>
   14b61:	xor    %edi,%edi
   14b63:	lea    0x406be(%rip),%rdx        # 55228 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc146>
   14b6a:	mov    0x8(%rsp),%r15
   14b6f:	mov    %r15,%rsi
   14b72:	call   5369f <core::panicking::panic_bounds_check>
   14b77:	lea    0x406c2(%rip),%rdx        # 55240 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc147>
   14b7e:	mov    $0x3ff,%edi
   14b83:	mov    %r15,%rsi
   14b86:	call   5369f <core::panicking::panic_bounds_check>
   14b8b:	lea    0x70(%rsp),%rax
   14b90:	lea    0x78(%rsp),%rdi
   14b95:	mov    %rax,0x78(%rsp)
   14b9a:	call   14746 <<fastrand::Rng>::u128::<core::ops::range::RangeFull>::{closure#0}>
   14b9f:	jmp    14c8a <drv_fastrand::main+0x38a>
   14ba4:	lea    0x1(%r12),%r9
   14ba9:	mov    %r9,0x18(%rsp)
   14bae:	cmp    $0xffffffffffffffff,%r12
   14bb2:	je     14c9d <drv_fastrand::main+0x39d>
   14bb8:	lea    0x1(%r12),%r13
   14bbd:	lea    (%rdx,%rsi,1),%rax
   14bc1:	mov    %rax,0x28(%rsp)
   14bc6:	mov    %rax,%r8
   14bc9:	xor    %rdi,%r8
   14bcc:	mov    %r8,%r11
   14bcf:	mul    %r11
   14bd2:	mov    %rax,%r8
   14bd5:	xor    %rdx,%r8
   14bd8:	mov    %r8,%rax
   14bdb:	mov    %r13,%r11
   14bde:	mul    %r11
   14be1:	imul   %r13,%r8
   14be5:	cmp    %r13,%r8
   14be8:	jb     14bf4 <drv_fastrand::main+0x2f4>
   14bea:	mov    0x28(%rsp),%r8
   14bef:	jmp    14cb3 <drv_fastrand::main+0x3b3>
   14bf4:	mov    %r13,%rax
   14bf7:	neg    %rax
   14bfa:	test   %r13,%r13
   14bfd:	je     14c8a <drv_fastrand::main+0x38a>
   14c03:	mov    %rdx,0x20(%rsp)
   14c08:	mov    %r13,%r11
   14c0b:	xor    %edx,%edx
   14c0d:	div    %r11
   14c10:	mov    %rdx,%r10
   14c13:	cmp    %r10,%r8
   14c16:	jae    14c80 <drv_fastrand::main+0x380>
   14c18:	mov    0x28(%rsp),%r8
   14c1d:	nopl   (%rax)
   14c20:	lea    (%r8,%rsi,1),%rax
   14c24:	mov    %rax,0x20(%rsp)
   14c29:	mov    %rax,%r9
   14c2c:	xor    %rdi,%r9
   14c2f:	mov    %r9,%r11
   14c32:	mul    %r11
   14c35:	mov    %rax,%r9
   14c38:	xor    %rdx,%r9
   14c3b:	mov    %r13,%rax
   14c3e:	mov    %r9,%r11
   14c41:	mul    %r11
   14c44:	imul   %r13,%r9
   14c48:	cmp    %r10,%r9
   14c4b:	jb     14c54 <drv_fastrand::main+0x354>
   14c4d:	mov    0x20(%rsp),%r8
   14c52:	jmp    14cb3 <drv_fastrand::main+0x3b3>
   14c54:	add    %rcx,%r8
   14c57:	mov    %r8,%rdx
   14c5a:	xor    %rdi,%rdx
   14c5d:	mov    %r8,%rax
   14c60:	mov    %rdx,%r11
   14c63:	mul    %r11
   14c66:	mov    %rax,%r9
   14c69:	xor    %rdx,%r9
   14c6c:	mov    %r13,%rax
   14c6f:	mov    %r9,%r11
   14c72:	mul    %r11
   14c75:	imul   %r13,%r9
   14c79:	cmp    %r10,%r9
   14c7c:	jae    14cb3 <drv_fastrand::main+0x3b3>
   14c7e:	jmp    14c20 <drv_fastrand::main+0x320>
   14c80:	mov    0x20(%rsp),%rdx
   14c85:	jmp    14bea <drv_fastrand::main+0x2ea>
   14c8a:	lea    0x405c7(%rip),%rdi        # 55258 <.Lkfrc_7c863adae1d48538__RNvMs_Cs9XRx9CAWMXU_8fastrandNtB4_3Rng11gen_mod_u64_alloc148>
   14c91:	call   53620 <core::panicking::panic_const::panic_const_rem_by_zero>
   14c96:	mov    0x30(%rsp),%rdi
   14c9b:	jmp    14cf1 <drv_fastrand::main+0x3f1>
   14c9d:	lea    (%rdx,%rsi,1),%r8
   14ca1:	mov    %r8,%rdx
   14ca4:	xor    %rdi,%rdx
   14ca7:	mov    %r8,%rax
   14caa:	mov    %rdx,%r11
   14cad:	mul    %r11
   14cb0:	xor    %rax,%rdx
   14cb3:	cmp    %r15,%rdx
   14cb6:	jae    14cee <drv_fastrand::main+0x3ee>
   14cb8:	mov    (%r14,%r12,8),%rax
   14cbc:	mov    %rax,0x50(%rsp)
   14cc1:	mov    (%r14,%rdx,8),%rax
   14cc5:	mov    %rax,(%r14,%r12,8)
   14cc9:	mov    0x50(%rsp),%rax
   14cce:	mov    %rax,(%r14,%rdx,8)
   14cd2:	mov    %rdx,0x30(%rsp)
   14cd7:	mov    %r8,%rdx
   14cda:	mov    0x10(%rsp),%r10
   14cdf:	mov    0x18(%rsp),%r12
   14ce4:	mov    0x38(%rsp),%r9
   14ce9:	jmp    149e8 <drv_fastrand::main+0xe8>
   14cee:	mov    %rdx,%rdi
   14cf1:	lea    0x40500(%rip),%rdx        # 551f8 <.Lkfrc_7c863adae1d48538__RINvMs0_Cs9XRx9CAWMXU_8fastrandNtB6_3Rng7shuffleyECsaGQ5pdgqW8e_12drv_fastrand_alloc141>
   14cf8:	mov    %r15,%rsi
   14cfb:	call   5369f <core::panicking::panic_bounds_check>
   14d00:	ud2
   14d02:	lea    0x3baf7(%rip),%rax        # 50800 <core::fmt::num::<impl core::fmt::LowerHex for u64>::fmt>
   14d09:	lea    0x88(%rsp),%rsi
   14d11:	lea    0x80(%rsp),%rcx
   14d19:	mov    %rcx,0x88(%rsp)
   14d21:	mov    %rax,0x90(%rsp)
   14d29:	lea    -0xfd65(%rip),%rdi        # 4fcb <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc1>
   14d30:	call   21080 <std::io::stdio::_print>
   14d35:	mov    0x40(%rsp),%r13
   14d3a:	test   %r13,%r13
   14d3d:	jne    14d43 <drv_fastrand::main+0x443>
   14d3f:	xor    %edx,%edx
   14d41:	jmp    14d56 <drv_fastrand::main+0x456>
   14d43:	shl    $0x3,%r13
   14d47:	mov    $0x8,%edx
   14d4c:	mov    %r14,0x58(%rsp)
   14d51:	mov    %r13,0x68(%rsp)
   14d56:	mov    0x58(%rsp),%rdi
   14d5b:	mov    0x68(%rsp),%rsi
   14d60:	test   %rdx,%rdx
   14d63:	je     14d6f <drv_fastrand::main+0x46f>
   14d65:	test   %rsi,%rsi
   14d68:	je     14d6f <drv_fastrand::main+0x46f>
   14d6a:	call   15640 <__rustc::__rust_dealloc>
   14d6f:	add    $0xb8,%rsp
   14d76:	pop    %r15
   14d78:	pop    %r14
   14d7a:	pop    %r13
   14d7c:	pop    %r12
   14d7e:	pop    %rbp
   14d7f:	pop    %rbx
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
