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
   1476c:	call   14de0 <<core::ops::range::RangeFull as core::ops::range::RangeBounds<u128>>::start_bound>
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
   1479f:	call   14de0 <<core::ops::range::RangeFull as core::ops::range::RangeBounds<u128>>::start_bound>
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
   1488c:	lea    0x4099d(%rip),%r14        # 55230 <.Lkfrc_7c863adae1d48538__RNCINvMs0_Cs9XRx9CAWMXU_8fastrandNtB8_3Rng4u128NtNtNtCs8nPosuWgJFh_4core3ops5range9RangeFullE0CsaGQ5pdgqW8e_12drv_fastrand_alloc143>
   14893:	mov    %r12,%rdi
   14896:	mov    %r13,%rsi
   14899:	mov    %r14,%rdx
   1489c:	mov    %r10,-0x110(%rbp)
   148a3:	mov    %rbx,-0x118(%rbp)
   148aa:	mov    %r12,-0x120(%rbp)
   148b1:	mov    %r13,-0x128(%rbp)
   148b8:	mov    %r14,-0x130(%rbp)
   148bf:	call   53880 <core::panicking::panic_fmt>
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
   14911:	movabs $0x123456789abcdef0,%rax
   1491b:	mov    %rax,0x68(%rsp)
   14920:	xor    %esi,%esi
   14922:	mov    $0x400,%edx
   14927:	lea    0x98(%rsp),%rdi
   1492f:	call   15100 <<alloc::vec::Vec<u64> as alloc::vec::spec_from_iter::SpecFromIter<u64, core::ops::range::Range<u64>>>::from_iter>
   14934:	mov    0x98(%rsp),%r13
   1493c:	mov    %r13,0x30(%rsp)
   14941:	mov    0xa0(%rsp),%r14
   14949:	mov    0xa8(%rsp),%r15
   14951:	mov    %r15,0x20(%rsp)
   14956:	movq   $0x0,0x80(%rsp)
   14962:	test   %r15,%r15
   14965:	seta   %r9b
   14969:	movzbl %r9b,%r9d
   1496d:	mov    %r9,0x18(%rsp)
   14972:	cmp    $0x3ff,%r15
   14979:	seta   %r10b
   1497d:	movzbl %r10b,%r10d
   14981:	mov    %r10,0x28(%rsp)
   14986:	movabs $0x2d358dccaa6c78a5,%rsi
   14990:	movabs $0x8bb84b93962eacc9,%rdi
   1499a:	mov    $0xf4240,%ebx
   1499f:	xor    %eax,%eax
   149a1:	xor    %edx,%edx
   149a3:	or     $0xffffffffffffffff,%r12
   149a7:	or     $0xffffffffffffffff,%rcx
   149ab:	cmp    %rcx,%rdx
   149ae:	seta   %bpl
   149b2:	movzbl %bpl,%ebp
   149b6:	cmp    %r12,%rax
   149b9:	seta   %al
   149bc:	movzbl %al,%eax
   149bf:	cmp    %rcx,%rdx
   149c2:	cmove  %eax,%ebp
   149c5:	movabs $0x5a6b1b9954d8f14a,%rcx
   149cf:	xor    %eax,%eax
   149d1:	cmp    $0x1f4,%eax
   149d6:	jge    14d1e <drv_fastrand::main+0x41e>
   149dc:	inc    %eax
   149de:	mov    %rax,(%rsp)
   149e2:	mov    $0x1,%r12d
   149e8:	mov    %rdx,0x8(%rsp)
   149ed:	cmp    %r15,%r12
   149f0:	jb     14bb4 <drv_fastrand::main+0x2b4>
   149f6:	xor    %eax,%eax
   149f8:	cmp    $0x7d0,%eax
   149fd:	jge    14b2c <drv_fastrand::main+0x22c>
   14a03:	inc    %eax
   14a05:	mov    %rax,0x10(%rsp)
   14a0a:	mov    0x80(%rsp),%r15
   14a12:	mov    %rsi,%rax
   14a15:	add    0x68(%rsp),%rax
   14a1a:	mov    %rax,0x68(%rsp)
   14a1f:	mov    %rax,%r13
   14a22:	xor    %rdi,%r13
   14a25:	mov    %r13,%r11
   14a28:	mul    %r11
   14a2b:	mov    %rax,%r13
   14a2e:	xor    %rdx,%r13
   14a31:	mov    %rbx,%rax
   14a34:	mov    %r13,%r11
   14a37:	mul    %r11
   14a3a:	imul   $0xf4240,%r13,%r13
   14a41:	cmp    $0xf4240,%r13
   14a48:	jb     14a4f <drv_fastrand::main+0x14f>
   14a4a:	jmp    14ad1 <drv_fastrand::main+0x1d1>
   14a4f:	cmp    $0x86ac0,%r13
   14a56:	jb     14a60 <drv_fastrand::main+0x160>
   14a58:	jmp    14ad1 <drv_fastrand::main+0x1d1>
   14a5a:	nopw   0x0(%rax,%rax,1)
   14a60:	mov    0x68(%rsp),%r13
   14a65:	lea    0x0(%r13,%rsi,1),%rax
   14a6a:	mov    %rax,0x68(%rsp)
   14a6f:	mov    %rax,%rdx
   14a72:	xor    %rdi,%rdx
   14a75:	mov    %rdx,%r11
   14a78:	mul    %r11
   14a7b:	xor    %rax,%rdx
   14a7e:	mov    %rbx,%rax
   14a81:	mov    %rdx,%r12
   14a84:	mov    %r12,%r11
   14a87:	mul    %r11
   14a8a:	imul   $0xf4240,%r12,%r12
   14a91:	cmp    $0x86ac0,%r12
   14a98:	jb     14a9c <drv_fastrand::main+0x19c>
   14a9a:	jmp    14ad1 <drv_fastrand::main+0x1d1>
   14a9c:	lea    0x0(%r13,%rcx,1),%rax
   14aa1:	mov    %rax,0x68(%rsp)
   14aa6:	mov    %rax,%rdx
   14aa9:	xor    %rdi,%rdx
   14aac:	mov    %rdx,%r11
   14aaf:	mul    %r11
   14ab2:	mov    %rax,%r12
   14ab5:	xor    %rdx,%r12
   14ab8:	mov    %rbx,%rax
   14abb:	mov    %r12,%r11
   14abe:	mul    %r11
   14ac1:	imul   $0xf4240,%r12,%r12
   14ac8:	cmp    $0x86ac0,%r12
   14acf:	jb     14a60 <drv_fastrand::main+0x160>
   14ad1:	add    %rdx,%r15
   14ad4:	mov    %r15,0x80(%rsp)
   14adc:	test   %ebp,%ebp
   14ade:	jne    14b25 <drv_fastrand::main+0x225>
   14ae0:	mov    0x68(%rsp),%r12
   14ae5:	lea    (%r12,%rsi,1),%rax
   14ae9:	mov    %rax,%rdx
   14aec:	xor    %rdi,%rdx
   14aef:	mov    %rdx,%r11
   14af2:	mul    %r11
   14af5:	mov    %rax,%r13
   14af8:	xor    %rdx,%r13
   14afb:	lea    (%r12,%rcx,1),%rax
   14aff:	mov    %rax,0x68(%rsp)
   14b04:	mov    %rax,%rdx
   14b07:	xor    %rdi,%rdx
   14b0a:	mov    %rdx,%r11
   14b0d:	mul    %r11
   14b10:	add    %r13,%r15
   14b13:	mov    %r15,0x80(%rsp)
   14b1b:	mov    0x10(%rsp),%rax
   14b20:	jmp    149f8 <drv_fastrand::main+0xf8>
   14b25:	mov    0x20(%rsp),%r15
   14b2a:	jmp    14b9b <drv_fastrand::main+0x29b>
   14b2c:	mov    0x80(%rsp),%rax
   14b34:	imul   $0x1f,%rax,%rax
   14b38:	test   %r9d,%r9d
   14b3b:	je     14b71 <drv_fastrand::main+0x271>
   14b3d:	mov    (%r14),%rdx
   14b40:	test   %r10d,%r10d
   14b43:	je     14b6a <drv_fastrand::main+0x26a>
   14b45:	xor    0x1ff8(%r14),%rdx
   14b4c:	add    %rdx,%rax
   14b4f:	mov    %rax,0x80(%rsp)
   14b57:	mov    (%rsp),%rax
   14b5b:	mov    0x8(%rsp),%rdx
   14b60:	mov    0x20(%rsp),%r15
   14b65:	jmp    149d1 <drv_fastrand::main+0xd1>
   14b6a:	mov    0x20(%rsp),%r15
   14b6f:	jmp    14b87 <drv_fastrand::main+0x287>
   14b71:	xor    %edi,%edi
   14b73:	lea    0x406ce(%rip),%rdx        # 55248 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc146>
   14b7a:	mov    0x20(%rsp),%r15
   14b7f:	mov    %r15,%rsi
   14b82:	call   536bf <core::panicking::panic_bounds_check>
   14b87:	lea    0x406d2(%rip),%rdx        # 55260 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc147>
   14b8e:	mov    $0x3ff,%edi
   14b93:	mov    %r15,%rsi
   14b96:	call   536bf <core::panicking::panic_bounds_check>
   14b9b:	lea    0x70(%rsp),%rax
   14ba0:	lea    0x78(%rsp),%rdi
   14ba5:	mov    %rax,0x78(%rsp)
   14baa:	call   14746 <<fastrand::Rng>::u128::<core::ops::range::RangeFull>::{closure#0}>
   14baf:	jmp    14ca3 <drv_fastrand::main+0x3a3>
   14bb4:	lea    0x1(%r12),%rdx
   14bb9:	mov    %rdx,0x10(%rsp)
   14bbe:	cmp    $0xffffffffffffffff,%r12
   14bc2:	je     14cb6 <drv_fastrand::main+0x3b6>
   14bc8:	lea    0x1(%r12),%r10
   14bcd:	mov    %rsi,%rax
   14bd0:	add    0x68(%rsp),%rax
   14bd5:	mov    %rax,0x68(%rsp)
   14bda:	mov    %rax,%r8
   14bdd:	xor    %rdi,%r8
   14be0:	mov    %r8,%r11
   14be3:	mul    %r11
   14be6:	mov    %rax,%r8
   14be9:	xor    %rdx,%r8
   14bec:	mov    %r8,%rax
   14bef:	mov    %r10,%r11
   14bf2:	mul    %r11
   14bf5:	imul   %r10,%r8
   14bf9:	cmp    %r10,%r8
   14bfc:	jb     14c03 <drv_fastrand::main+0x303>
   14bfe:	jmp    14cd2 <drv_fastrand::main+0x3d2>
   14c03:	mov    %r10,%rax
   14c06:	neg    %rax
   14c09:	test   %r10,%r10
   14c0c:	je     14ca3 <drv_fastrand::main+0x3a3>
   14c12:	mov    %rdx,0x8(%rsp)
   14c17:	mov    %r10,%r11
   14c1a:	xor    %edx,%edx
   14c1c:	div    %r11
   14c1f:	mov    %rdx,%r13
   14c22:	cmp    %r13,%r8
   14c25:	jb     14c40 <drv_fastrand::main+0x340>
   14c27:	mov    0x8(%rsp),%rdx
   14c2c:	jmp    14cd2 <drv_fastrand::main+0x3d2>
   14c31:	nopw   0x0(%rax,%rax,1)
   14c3a:	nopw   0x0(%rax,%rax,1)
   14c40:	mov    0x68(%rsp),%r8
   14c45:	lea    (%r8,%rsi,1),%rax
   14c49:	mov    %rax,0x68(%rsp)
   14c4e:	mov    %rax,%rdx
   14c51:	xor    %rdi,%rdx
   14c54:	mov    %rdx,%r11
   14c57:	mul    %r11
   14c5a:	xor    %rax,%rdx
   14c5d:	mov    %r10,%rax
   14c60:	mov    %rdx,%r9
   14c63:	mov    %r9,%r11
   14c66:	mul    %r11
   14c69:	imul   %r10,%r9
   14c6d:	cmp    %r13,%r9
   14c70:	jb     14c74 <drv_fastrand::main+0x374>
   14c72:	jmp    14cd2 <drv_fastrand::main+0x3d2>
   14c74:	lea    (%r8,%rcx,1),%rax
   14c78:	mov    %rax,0x68(%rsp)
   14c7d:	mov    %rax,%rdx
   14c80:	xor    %rdi,%rdx
   14c83:	mov    %rdx,%r11
   14c86:	mul    %r11
   14c89:	mov    %rax,%r8
   14c8c:	xor    %rdx,%r8
   14c8f:	mov    %r10,%rax
   14c92:	mov    %r8,%r11
   14c95:	mul    %r11
   14c98:	imul   %r10,%r8
   14c9c:	cmp    %r13,%r8
   14c9f:	jb     14c40 <drv_fastrand::main+0x340>
   14ca1:	jmp    14cd2 <drv_fastrand::main+0x3d2>
   14ca3:	lea    0x405ce(%rip),%rdi        # 55278 <.Lkfrc_7c863adae1d48538__RNvMs_Cs9XRx9CAWMXU_8fastrandNtB4_3Rng11gen_mod_u64_alloc148>
   14caa:	call   53640 <core::panicking::panic_const::panic_const_rem_by_zero>
   14caf:	mov    0x8(%rsp),%rdi
   14cb4:	jmp    14d0d <drv_fastrand::main+0x40d>
   14cb6:	mov    %rsi,%rax
   14cb9:	add    0x68(%rsp),%rax
   14cbe:	mov    %rax,0x68(%rsp)
   14cc3:	mov    %rax,%rdx
   14cc6:	xor    %rdi,%rdx
   14cc9:	mov    %rdx,%r11
   14ccc:	mul    %r11
   14ccf:	xor    %rax,%rdx
   14cd2:	cmp    %r15,%rdx
   14cd5:	jae    14d0a <drv_fastrand::main+0x40a>
   14cd7:	mov    (%r14,%r12,8),%rax
   14cdb:	mov    %rax,0x48(%rsp)
   14ce0:	mov    (%r14,%rdx,8),%rax
   14ce4:	mov    %rax,(%r14,%r12,8)
   14ce8:	mov    0x48(%rsp),%rax
   14ced:	mov    %rax,(%r14,%rdx,8)
   14cf1:	mov    %rdx,0x8(%rsp)
   14cf6:	mov    0x10(%rsp),%r12
   14cfb:	mov    0x18(%rsp),%r9
   14d00:	mov    0x28(%rsp),%r10
   14d05:	jmp    149ed <drv_fastrand::main+0xed>
   14d0a:	mov    %rdx,%rdi
   14d0d:	lea    0x40504(%rip),%rdx        # 55218 <.Lkfrc_7c863adae1d48538__RINvMs0_Cs9XRx9CAWMXU_8fastrandNtB6_3Rng7shuffleyECsaGQ5pdgqW8e_12drv_fastrand_alloc141>
   14d14:	mov    %r15,%rsi
   14d17:	call   536bf <core::panicking::panic_bounds_check>
   14d1c:	ud2
   14d1e:	lea    0x3bafb(%rip),%rax        # 50820 <core::fmt::num::<impl core::fmt::LowerHex for u64>::fmt>
   14d25:	lea    0x88(%rsp),%rsi
   14d2d:	lea    0x80(%rsp),%rcx
   14d35:	mov    %rcx,0x88(%rsp)
   14d3d:	mov    %rax,0x90(%rsp)
   14d45:	lea    -0xfd81(%rip),%rdi        # 4fcb <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc1>
   14d4c:	call   210a0 <std::io::stdio::_print>
   14d51:	mov    0x30(%rsp),%r13
   14d56:	test   %r13,%r13
   14d59:	jne    14d5f <drv_fastrand::main+0x45f>
   14d5b:	xor    %edx,%edx
   14d5d:	jmp    14d72 <drv_fastrand::main+0x472>
   14d5f:	shl    $0x3,%r13
   14d63:	mov    $0x8,%edx
   14d68:	mov    %r14,0x50(%rsp)
   14d6d:	mov    %r13,0x60(%rsp)
   14d72:	mov    0x50(%rsp),%rdi
   14d77:	mov    0x60(%rsp),%rsi
   14d7c:	test   %rdx,%rdx
   14d7f:	je     14d8b <drv_fastrand::main+0x48b>
   14d81:	test   %rsi,%rsi
   14d84:	je     14d8b <drv_fastrand::main+0x48b>
   14d86:	call   15660 <__rustc::__rust_dealloc>
   14d8b:	add    $0xb8,%rsp
   14d92:	pop    %r15
   14d94:	pop    %r14
   14d96:	pop    %r13
   14d98:	pop    %r12
   14d9a:	pop    %rbp
   14d9b:	pop    %rbx
   14d9c:	ret
   14d9d:	int3
   14d9e:	int3
   14d9f:	int3
