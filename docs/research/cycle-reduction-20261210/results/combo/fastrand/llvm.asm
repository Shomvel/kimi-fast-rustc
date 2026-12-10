0000000000014400 <drv_fastrand::main>:
   14400:	push   rbp
   14401:	push   r15
   14403:	push   r14
   14405:	push   r13
   14407:	push   r12
   14409:	push   rbx
   1440a:	sub    rsp,0x28
   1440e:	call   QWORD PTR [rip+0x415dc]        # 559f0 <_DYNAMIC+0x228>
   14414:	mov    edi,0x2000
   14419:	mov    esi,0x8
   1441e:	call   QWORD PTR [rip+0x415d4]        # 559f8 <_DYNAMIC+0x230>
   14424:	test   rax,rax
   14427:	je     14708 <drv_fastrand::main+0x308>
   1442d:	mov    rbx,rax
   14430:	movdqa xmm0,XMMWORD PTR [rip+0xffffffffffff0998]        # 4dd0 <__abi_tag+0x4ad4>
   14438:	mov    eax,0xe
   1443d:	movdqa xmm1,XMMWORD PTR [rip+0xffffffffffff096b]        # 4db0 <__abi_tag+0x4ab4>
   14445:	movdqa xmm2,XMMWORD PTR [rip+0xffffffffffff0ad3]        # 4f20 <__abi_tag+0x4c24>
   1444d:	movdqa xmm3,XMMWORD PTR [rip+0xffffffffffff08ab]        # 4d00 <__abi_tag+0x4a04>
   14455:	movdqa xmm4,XMMWORD PTR [rip+0xffffffffffff0ad3]        # 4f30 <__abi_tag+0x4c34>
   1445d:	movdqa xmm5,XMMWORD PTR [rip+0xffffffffffff092b]        # 4d90 <__abi_tag+0x4a94>
   14465:	movdqa xmm6,XMMWORD PTR [rip+0xffffffffffff08f3]        # 4d60 <__abi_tag+0x4a64>
   1446d:	movdqa xmm7,XMMWORD PTR [rip+0xffffffffffff08cb]        # 4d40 <__abi_tag+0x4a44>
   14475:	movdqa xmm8,XMMWORD PTR [rip+0xffffffffffff0a82]        # 4f00 <__abi_tag+0x4c04>
   1447e:	xchg   ax,ax
   14480:	movdqa xmm9,xmm0
   14485:	paddq  xmm9,xmm1
   1448a:	movdqu XMMWORD PTR [rbx+rax*8-0x70],xmm0
   14490:	movdqu XMMWORD PTR [rbx+rax*8-0x60],xmm9
   14497:	movdqa xmm9,xmm0
   1449c:	paddq  xmm9,xmm2
   144a1:	movdqa xmm10,xmm0
   144a6:	paddq  xmm10,xmm3
   144ab:	movdqu XMMWORD PTR [rbx+rax*8-0x50],xmm9
   144b2:	movdqu XMMWORD PTR [rbx+rax*8-0x40],xmm10
   144b9:	movdqa xmm9,xmm0
   144be:	paddq  xmm9,xmm4
   144c3:	movdqa xmm10,xmm0
   144c8:	paddq  xmm10,xmm5
   144cd:	movdqu XMMWORD PTR [rbx+rax*8-0x30],xmm9
   144d4:	movdqu XMMWORD PTR [rbx+rax*8-0x20],xmm10
   144db:	movdqa xmm9,xmm0
   144e0:	paddq  xmm9,xmm6
   144e5:	movdqa xmm10,xmm0
   144ea:	paddq  xmm10,xmm7
   144ef:	movdqu XMMWORD PTR [rbx+rax*8-0x10],xmm9
   144f6:	movdqu XMMWORD PTR [rbx+rax*8],xmm10
   144fc:	paddq  xmm0,xmm8
   14501:	add    rax,0x10
   14505:	cmp    rax,0x40e
   1450b:	jne    14480 <drv_fastrand::main+0x80>
   14511:	movabs r8,0x8bb84b93962eacc9
   1451b:	movabs r9,0x5a6b1b9954d8f14a
   14525:	movabs r10,0x2d358dccaa6c78a5
   1452f:	xor    eax,eax
   14531:	movabs r15,0x123456789abcdef0
   1453b:	mov    r14d,0xf4240
   14541:	xor    ecx,ecx
   14543:	jmp    14577 <drv_fastrand::main+0x177>
   14545:	data16 cs nop WORD PTR [rax+rax*1+0x0]
   14550:	mov    rax,rcx
   14553:	shl    rax,0x5
   14557:	sub    rax,rcx
   1455a:	mov    rcx,QWORD PTR [rbx+0x1ff8]
   14561:	xor    rcx,QWORD PTR [rbx]
   14564:	add    rcx,rax
   14567:	mov    rax,QWORD PTR [rsp+0x8]
   1456c:	cmp    eax,0x1f4
   14571:	je     146b9 <drv_fastrand::main+0x2b9>
   14577:	inc    eax
   14579:	mov    QWORD PTR [rsp+0x8],rax
   1457e:	mov    r12d,0x1
   14584:	jmp    145b0 <drv_fastrand::main+0x1b0>
   14586:	cs nop WORD PTR [rax+rax*1+0x0]
   14590:	mov    r15,rbp
   14593:	mov    rax,QWORD PTR [rbx+r13*8]
   14597:	mov    rsi,QWORD PTR [rbx+rdx*8]
   1459b:	mov    QWORD PTR [rbx+r13*8],rsi
   1459f:	mov    QWORD PTR [rbx+rdx*8],rax
   145a3:	cmp    r13,0x3ff
   145aa:	je     14630 <drv_fastrand::main+0x230>
   145b0:	mov    r13,r12
   145b3:	inc    r12
   145b6:	lea    rbp,[r15+r10*1]
   145ba:	mov    rax,rbp
   145bd:	xor    rax,r8
   145c0:	mul    rbp
   145c3:	xor    rax,rdx
   145c6:	mul    r12
   145c9:	cmp    rax,r13
   145cc:	ja     14590 <drv_fastrand::main+0x190>
   145ce:	mov    rdi,rax
   145d1:	mov    r11,rdx
   145d4:	mov    rax,r13
   145d7:	not    rax
   145da:	xor    edx,edx
   145dc:	div    r12
   145df:	cmp    rdi,rdx
   145e2:	jae    14620 <drv_fastrand::main+0x220>
   145e4:	mov    rsi,rdx
   145e7:	add    r15,r9
   145ea:	nop    WORD PTR [rax+rax*1+0x0]
   145f0:	mov    rax,r15
   145f3:	xor    rax,r8
   145f6:	mul    r15
   145f9:	add    rbp,r10
   145fc:	xor    rdx,rax
   145ff:	mov    rax,r12
   14602:	imul   rax,rdx
   14606:	add    r15,r10
   14609:	cmp    rax,rsi
   1460c:	jb     145f0 <drv_fastrand::main+0x1f0>
   1460e:	mov    rax,rdx
   14611:	mul    r12
   14614:	jmp    14590 <drv_fastrand::main+0x190>
   14619:	nop    DWORD PTR [rax+0x0]
   14620:	mov    r15,rbp
   14623:	mov    rdx,r11
   14626:	jmp    14593 <drv_fastrand::main+0x193>
   1462b:	nop    DWORD PTR [rax+rax*1+0x0]
   14630:	xor    esi,esi
   14632:	jmp    14670 <drv_fastrand::main+0x270>
   14634:	data16 data16 cs nop WORD PTR [rax+rax*1+0x0]
   14640:	mov    r11,rcx
   14643:	add    r11,rdx
   14646:	lea    rcx,[rdi+r10*1]
   1464a:	mov    rax,rcx
   1464d:	xor    rax,r8
   14650:	mul    rcx
   14653:	inc    esi
   14655:	mov    rcx,rdx
   14658:	xor    rcx,rax
   1465b:	add    rcx,r11
   1465e:	mov    r15,rdi
   14661:	add    r15,r9
   14664:	cmp    esi,0x7d0
   1466a:	je     14550 <drv_fastrand::main+0x150>
   14670:	lea    rdi,[r15+r10*1]
   14674:	mov    rax,rdi
   14677:	xor    rax,r8
   1467a:	mul    rdi
   1467d:	xor    rax,rdx
   14680:	mul    r14
   14683:	cmp    rax,0x86abf
   14689:	ja     14640 <drv_fastrand::main+0x240>
   1468b:	add    r15,r9
   1468e:	xchg   ax,ax
   14690:	add    rdi,r10
   14693:	mov    rax,r15
   14696:	xor    rax,r8
   14699:	mul    r15
   1469c:	xor    rdx,rax
   1469f:	imul   rax,rdx,0xf4240
   146a6:	add    r15,r10
   146a9:	cmp    rax,0x86ac0
   146af:	jb     14690 <drv_fastrand::main+0x290>
   146b1:	mov    rax,rdx
   146b4:	mul    r14
   146b7:	jmp    14640 <drv_fastrand::main+0x240>
   146b9:	mov    QWORD PTR [rsp+0x10],rcx
   146be:	lea    rax,[rsp+0x10]
   146c3:	mov    QWORD PTR [rsp+0x18],rax
   146c8:	mov    rax,QWORD PTR [rip+0x41331]        # 55a00 <_DYNAMIC+0x238>
   146cf:	mov    QWORD PTR [rsp+0x20],rax
   146d4:	lea    rdi,[rip+0xffffffffffff08a5]        # 4f80 <__abi_tag+0x4c84>
   146db:	lea    rsi,[rsp+0x18]
   146e0:	call   QWORD PTR [rip+0x41322]        # 55a08 <_DYNAMIC+0x240>
   146e6:	mov    esi,0x2000
   146eb:	mov    edx,0x8
   146f0:	mov    rdi,rbx
   146f3:	call   QWORD PTR [rip+0x41317]        # 55a10 <_DYNAMIC+0x248>
   146f9:	add    rsp,0x28
   146fd:	pop    rbx
   146fe:	pop    r12
   14700:	pop    r13
   14702:	pop    r14
   14704:	pop    r15
   14706:	pop    rbp
   14707:	ret
   14708:	mov    edi,0x8
   1470d:	mov    esi,0x2000
   14712:	call   QWORD PTR [rip+0x41300]        # 55a18 <_DYNAMIC+0x250>
   14718:	int3
   14719:	int3
   1471a:	int3
   1471b:	int3
   1471c:	int3
   1471d:	int3
   1471e:	int3
   1471f:	int3
