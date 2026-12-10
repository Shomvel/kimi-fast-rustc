0000000000014440 <drv_fastrand::main>:
   14440:	push   rbx
   14441:	push   rbp
   14442:	push   r12
   14444:	push   r13
   14446:	push   r14
   14448:	push   r15
   1444a:	sub    rsp,0x88
   14451:	xor    esi,esi
   14453:	mov    edx,0x400
   14458:	lea    rdi,[rsp+0x68]
   1445d:	call   14ac0 <<alloc::vec::Vec<u64> as alloc::vec::spec_from_iter::SpecFromIter<u64, core::ops::range::Range<u64>>>::from_iter>
   14462:	mov    r12,QWORD PTR [rsp+0x68]
   14467:	mov    QWORD PTR [rsp+0x30],r12
   1446c:	mov    r13,QWORD PTR [rsp+0x70]
   14471:	mov    r14,QWORD PTR [rsp+0x78]
   14476:	mov    QWORD PTR [rsp+0x8],r14
   1447b:	mov    QWORD PTR [rsp+0x50],0x0
   14484:	test   r14,r14
   14487:	seta   r9b
   1448b:	movzx  r9d,r9b
   1448f:	cmp    r14,0x3ff
   14496:	seta   r10b
   1449a:	movzx  r10d,r10b
   1449e:	mov    QWORD PTR [rsp+0x18],r10
   144a3:	movabs rbp,0x2d358dccaa6c78a5
   144ad:	movabs rsi,0x8bb84b93962eacc9
   144b7:	mov    edi,0xf4240
   144bc:	movabs rbx,0x5a6b1b9954d8f14a
   144c6:	movabs rax,0x123456789abcdef0
   144d0:	xor    edx,edx
   144d2:	mov    QWORD PTR [rsp+0x20],rdx
   144d7:	cmp    edx,0x1f4
   144dd:	jge    14783 <drv_fastrand::main+0x343>
   144e3:	inc    edx
   144e5:	mov    QWORD PTR [rsp],rdx
   144e9:	mov    r12d,0x1
   144ef:	cmp    r12,r14
   144f2:	jb     14637 <drv_fastrand::main+0x1f7>
   144f8:	xor    r12d,r12d
   144fb:	cmp    r12d,0x7d0
   14502:	jge    145cd <drv_fastrand::main+0x18d>
   14508:	inc    r12d
   1450b:	mov    r14,QWORD PTR [rsp+0x50]
   14510:	add    rax,rbp
   14513:	mov    r15,rax
   14516:	xor    r15,rsi
   14519:	mov    rcx,rax
   1451c:	mov    r11,r15
   1451f:	mul    r11
   14522:	xor    rdx,rax
   14525:	mov    rax,rdi
   14528:	mov    r11,rdx
   1452b:	mul    r11
   1452e:	cmp    rax,0xf4240
   14534:	jb     14538 <drv_fastrand::main+0xf8>
   14536:	jmp    145a4 <drv_fastrand::main+0x164>
   14538:	cmp    rax,0x86ac0
   1453e:	jae    145a4 <drv_fastrand::main+0x164>
   14540:	mov    r15,rcx
   14543:	nop    WORD PTR [rax+rax*1+0x0]
   1454c:	nop    DWORD PTR [rax+0x0]
   14550:	lea    rcx,[r15+rbp*1]
   14554:	mov    rdx,rcx
   14557:	xor    rdx,rsi
   1455a:	mov    rax,rcx
   1455d:	mov    r11,rdx
   14560:	mul    r11
   14563:	xor    rdx,rax
   14566:	mov    rax,rdi
   14569:	mov    r11,rdx
   1456c:	mul    r11
   1456f:	cmp    rax,0x86ac0
   14575:	jb     14579 <drv_fastrand::main+0x139>
   14577:	jmp    145a4 <drv_fastrand::main+0x164>
   14579:	add    r15,rbx
   1457c:	mov    rcx,r15
   1457f:	xor    rcx,rsi
   14582:	mov    rax,r15
   14585:	mov    r11,rcx
   14588:	mul    r11
   1458b:	xor    rdx,rax
   1458e:	mov    rax,rdi
   14591:	mov    r11,rdx
   14594:	mul    r11
   14597:	cmp    rax,0x86ac0
   1459d:	jae    145a1 <drv_fastrand::main+0x161>
   1459f:	jmp    14550 <drv_fastrand::main+0x110>
   145a1:	mov    rcx,r15
   145a4:	add    r14,rdx
   145a7:	lea    rax,[rcx+rbp*1]
   145ab:	mov    rdx,rax
   145ae:	xor    rdx,rsi
   145b1:	mov    r11,rdx
   145b4:	mul    r11
   145b7:	xor    rax,rdx
   145ba:	add    rcx,rbx
   145bd:	add    r14,rax
   145c0:	mov    QWORD PTR [rsp+0x50],r14
   145c5:	mov    rax,rcx
   145c8:	jmp    144fb <drv_fastrand::main+0xbb>
   145cd:	mov    rcx,QWORD PTR [rsp+0x50]
   145d2:	imul   rcx,rcx,0x1f
   145d6:	test   r9d,r9d
   145d9:	je     14608 <drv_fastrand::main+0x1c8>
   145db:	mov    rdx,QWORD PTR [r13+0x0]
   145df:	test   r10d,r10d
   145e2:	je     14601 <drv_fastrand::main+0x1c1>
   145e4:	xor    rdx,QWORD PTR [r13+0x1ff8]
   145eb:	add    rcx,rdx
   145ee:	mov    QWORD PTR [rsp+0x50],rcx
   145f3:	mov    rdx,QWORD PTR [rsp]
   145f7:	mov    r14,QWORD PTR [rsp+0x8]
   145fc:	jmp    144d7 <drv_fastrand::main+0x97>
   14601:	mov    r14,QWORD PTR [rsp+0x8]
   14606:	jmp    1461e <drv_fastrand::main+0x1de>
   14608:	xor    edi,edi
   1460a:	lea    rdx,[rip+0x3fb0f]        # 54120 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc146>
   14611:	mov    r14,QWORD PTR [rsp+0x8]
   14616:	mov    rsi,r14
   14619:	call   525af <core::panicking::panic_bounds_check>
   1461e:	lea    rdx,[rip+0x3fb13]        # 54138 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc147>
   14625:	mov    edi,0x3ff
   1462a:	mov    rsi,r14
   1462d:	call   525af <core::panicking::panic_bounds_check>
   14632:	jmp    1470c <drv_fastrand::main+0x2cc>
   14637:	lea    rcx,[r12+0x1]
   1463c:	mov    QWORD PTR [rsp+0x10],rcx
   14641:	cmp    r12,0xffffffffffffffff
   14645:	je     1471f <drv_fastrand::main+0x2df>
   1464b:	lea    rcx,[r12+0x1]
   14650:	add    rax,rbp
   14653:	mov    QWORD PTR [rsp+0x28],rax
   14658:	mov    r15,rax
   1465b:	xor    r15,rsi
   1465e:	mov    r11,r15
   14661:	mul    r11
   14664:	xor    rax,rdx
   14667:	mov    r11,rcx
   1466a:	mul    r11
   1466d:	mov    r15,rax
   14670:	cmp    r15,rcx
   14673:	jb     1467f <drv_fastrand::main+0x23f>
   14675:	mov    r15,QWORD PTR [rsp+0x28]
   1467a:	jmp    14735 <drv_fastrand::main+0x2f5>
   1467f:	mov    rax,rcx
   14682:	neg    rax
   14685:	test   rcx,rcx
   14688:	je     1470c <drv_fastrand::main+0x2cc>
   1468e:	mov    QWORD PTR [rsp+0x20],rdx
   14693:	mov    r11,rcx
   14696:	xor    edx,edx
   14698:	div    r11
   1469b:	mov    r8,rdx
   1469e:	cmp    r15,r8
   146a1:	jae    14702 <drv_fastrand::main+0x2c2>
   146a3:	mov    r15,QWORD PTR [rsp+0x28]
   146a8:	nop    DWORD PTR [rax+rax*1+0x0]
   146b0:	lea    rax,[r15+rbp*1]
   146b4:	mov    QWORD PTR [rsp+0x20],rax
   146b9:	mov    r10,rax
   146bc:	xor    r10,rsi
   146bf:	mov    r11,r10
   146c2:	mul    r11
   146c5:	xor    rdx,rax
   146c8:	mov    rax,rcx
   146cb:	mov    r11,rdx
   146ce:	mul    r11
   146d1:	cmp    rax,r8
   146d4:	jb     146dd <drv_fastrand::main+0x29d>
   146d6:	mov    r15,QWORD PTR [rsp+0x20]
   146db:	jmp    14735 <drv_fastrand::main+0x2f5>
   146dd:	add    r15,rbx
   146e0:	mov    rdx,r15
   146e3:	xor    rdx,rsi
   146e6:	mov    rax,r15
   146e9:	mov    r11,rdx
   146ec:	mul    r11
   146ef:	xor    rdx,rax
   146f2:	mov    rax,rcx
   146f5:	mov    r11,rdx
   146f8:	mul    r11
   146fb:	cmp    rax,r8
   146fe:	jae    14735 <drv_fastrand::main+0x2f5>
   14700:	jmp    146b0 <drv_fastrand::main+0x270>
   14702:	mov    rdx,QWORD PTR [rsp+0x20]
   14707:	jmp    14675 <drv_fastrand::main+0x235>
   1470c:	lea    rdi,[rip+0x3fa3d]        # 54150 <.Lkfrc_7c863adae1d48538__RNvMs_Cs9XRx9CAWMXU_8fastrandNtB4_3Rng11gen_mod_u64_alloc148>
   14713:	call   52530 <core::panicking::panic_const::panic_const_rem_by_zero>
   14718:	mov    rdi,QWORD PTR [rsp+0x20]
   1471d:	jmp    14772 <drv_fastrand::main+0x332>
   1471f:	lea    r15,[rax+rbp*1]
   14723:	mov    rcx,r15
   14726:	xor    rcx,rsi
   14729:	mov    rax,r15
   1472c:	mov    r11,rcx
   1472f:	mul    r11
   14732:	xor    rdx,rax
   14735:	cmp    rdx,r14
   14738:	jae    1476f <drv_fastrand::main+0x32f>
   1473a:	mov    rax,QWORD PTR [r13+r12*8+0x0]
   1473f:	mov    QWORD PTR [rsp+0x48],rax
   14744:	mov    rax,QWORD PTR [r13+rdx*8+0x0]
   14749:	mov    QWORD PTR [r13+r12*8+0x0],rax
   1474e:	mov    rax,QWORD PTR [rsp+0x48]
   14753:	mov    QWORD PTR [r13+rdx*8+0x0],rax
   14758:	mov    QWORD PTR [rsp+0x20],rdx
   1475d:	mov    rax,r15
   14760:	mov    r12,QWORD PTR [rsp+0x10]
   14765:	mov    r10,QWORD PTR [rsp+0x18]
   1476a:	jmp    144ef <drv_fastrand::main+0xaf>
   1476f:	mov    rdi,rdx
   14772:	lea    rdx,[rip+0x3f98f]        # 54108 <.Lkfrc_7c863adae1d48538__RINvMs0_Cs9XRx9CAWMXU_8fastrandNtB6_3Rng7shuffleyECsaGQ5pdgqW8e_12drv_fastrand_alloc141>
   14779:	mov    rsi,r14
   1477c:	call   525af <core::panicking::panic_bounds_check>
   14781:	ud2
   14783:	lea    rax,[rip+0x3b0a6]        # 4f830 <core::fmt::num::<impl core::fmt::LowerHex for u64>::fmt>
   1478a:	lea    rsi,[rsp+0x58]
   1478f:	lea    rcx,[rsp+0x50]
   14794:	mov    QWORD PTR [rsp+0x58],rcx
   14799:	mov    QWORD PTR [rsp+0x60],rax
   1479e:	lea    rdi,[rip+0xffffffffffff0662]        # 4e07 <.Lkfrc_7c863adae1d48538__RNvCsaGQ5pdgqW8e_12drv_fastrand4main_alloc1>
   147a5:	call   20760 <std::io::stdio::_print>
   147aa:	mov    rsi,QWORD PTR [rsp+0x30]
   147af:	test   rsi,rsi
   147b2:	je     147ce <drv_fastrand::main+0x38e>
   147b4:	shl    rsi,0x3
   147b8:	mov    edx,0x8
   147bd:	test   edx,edx
   147bf:	je     147ce <drv_fastrand::main+0x38e>
   147c1:	test   rsi,rsi
   147c4:	je     147ce <drv_fastrand::main+0x38e>
   147c6:	mov    rdi,r13
   147c9:	call   14d20 <__rustc::__rust_dealloc>
   147ce:	add    rsp,0x88
   147d5:	pop    r15
   147d7:	pop    r14
   147d9:	pop    r13
   147db:	pop    r12
   147dd:	pop    rbp
   147de:	pop    rbx
   147df:	ret
