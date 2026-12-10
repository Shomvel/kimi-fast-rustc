
/Users/shom/Downloads/kfrc-return-copies-e2b-1210/direct/serde_json/driver:	file format elf64-x86-64

Disassembly of section .text:

000000000001ff00 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>>:
   1ff00:      	push	rbx
   1ff01:      	push	rbp
   1ff02:      	push	r12
   1ff04:      	push	r13
   1ff06:      	push	r14
   1ff08:      	push	r15
   1ff0a:      	sub	rsp, 888
   1ff11:      	mov	qword ptr [rsp + 24], rdi
   1ff16:      	and	edx, 1
   1ff19:      	lea	r13, [rsp + 240]
   1ff21:      	mov	qword ptr [rsp + 240], rsi
   1ff29:      	mov	byte ptr [rsp + 248], dl
   1ff30:      	lea	rdi, [rsp + 224]
   1ff38:      	mov	rsi, r13
   1ff3b:      	call	0x1ab80 <<serde_json::de::MapAccess<_> as serde_core::de::MapAccess>::next_key_seed::has_next_key::<serde_json::read::StrRead>>
   1ff40:      	movzx	eax, byte ptr [rsp + 224]
   1ff48:      	test	eax, eax
   1ff4a:      	jne	0x20a96 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb96>
   1ff50:      	movzx	eax, byte ptr [rsp + 225]
   1ff58:      	test	eax, eax
   1ff5a:      	jne	0x20002 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x102>
   1ff60:      	mov	eax, dword ptr [rsp + 161]
   1ff67:      	movzx	ecx, word ptr [rsp + 165]
   1ff6f:      	movzx	edx, byte ptr [rsp + 167]
   1ff77:      	mov	byte ptr [rsp + 776], 5
   1ff7f:      	mov	dword ptr [rsp + 777], eax
   1ff86:      	mov	word ptr [rsp + 781], cx
   1ff8e:      	mov	byte ptr [rsp + 783], dl
   1ff95:      	mov	qword ptr [rsp + 784], 0
   1ffa1:      	mov	qword ptr [rsp + 792], 0
   1ffad:      	mov	qword ptr [rsp + 800], 0
   1ffb9:      	mov	rax, qword ptr [rsp + 776]
   1ffc1:      	mov	rdi, qword ptr [rsp + 24]
   1ffc6:      	mov	qword ptr [rdi], rax
   1ffc9:      	mov	rax, qword ptr [rsp + 784]
   1ffd1:      	mov	qword ptr [rdi + 8], rax
   1ffd5:      	mov	rax, qword ptr [rsp + 792]
   1ffdd:      	mov	qword ptr [rdi + 16], rax
   1ffe1:      	mov	rax, qword ptr [rsp + 800]
   1ffe9:      	mov	qword ptr [rdi + 24], rax
   1ffed:      	mov	rax, rdi
   1fff0:      	add	rsp, 888
   1fff7:      	pop	r15
   1fff9:      	pop	r14
   1fffb:      	pop	r13
   1fffd:      	pop	r12
   1ffff:      	pop	rbp
   20000:      	pop	rbx
   20001:      	ret
   20002:      	mov	rsi, qword ptr [rsp + 240]
   2000a:      	lea	rdi, [rsp + 376]
   20012:      	call	0x20af0 <<serde_json::de::MapKey<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<serde_json::value::de::KeyClassifier>>
   20017:      	mov	r14, qword ptr [rsp + 376]
   2001f:      	mov	r15, qword ptr [rsp + 384]
   20027:      	mov	rbp, qword ptr [rsp + 392]
   2002f:      	movabs	rax, -9223372036854775808
   20039:      	cmp	r14, rax
   2003c:      	jne	0x20053 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x153>
   2003e:      	mov	qword ptr [rsp + 784], r15
   20046:      	mov	byte ptr [rsp + 776], 6
   2004e:      	jmp	0x1ffb9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20053:      	movabs	rcx, -9223372036854775807
   2005d:      	cmp	r14, rcx
   20060:      	jne	0x20064 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x164>
   20062:      	jmp	0x2003e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x13e>
   20064:      	mov	qword ptr [rsp + 496], 0
   20070:      	mov	qword ptr [rsp + 504], 0
   2007c:      	mov	qword ptr [rsp + 512], 0
   20088:      	mov	rsi, qword ptr [rsp + 240]
   20090:      	lea	rdi, [rsp + 208]
   20098:      	mov	rbx, rsi
   2009b:      	call	0x1c240 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::parse_whitespace>
   200a0:      	movzx	eax, byte ptr [rsp + 208]
   200a8:      	test	eax, eax
   200aa:      	jne	0x20395 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x495>
   200b0:      	movzx	eax, byte ptr [rsp + 209]
   200b8:      	movzx	ecx, byte ptr [rsp + 210]
   200c0:      	test	eax, eax
   200c2:      	je	0x2036a <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x46a>
   200c8:      	cmp	ecx, 58
   200cb:      	je	0x20354 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x454>
   200d1:      	lea	rsi, [rsp + 472]
   200d9:      	mov	qword ptr [rsp + 472], 6
   200e5:      	movdqu	xmm0, xmmword ptr [rsp + 168]
   200ee:      	movdqu	xmmword ptr [rsp + 480], xmm0
   200f7:      	mov	rdi, rbx
   200fa:      	call	0x1b850 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   200ff:      	mov	qword ptr [rsp + 184], rax
   20107:      	mov	rax, qword ptr [rsp + 184]
   2010f:      	test	rax, rax
   20112:      	jne	0x203a2 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4a2>
   20118:      	lea	rdi, [rsp + 680]
   20120:      	mov	rsi, rbx
   20123:      	call	0x1ad40 <<&mut serde_json::de::Deserializer<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor>>
   20128:      	movdqu	xmm0, xmmword ptr [rsp + 680]
   20131:      	movdqu	xmmword ptr [rsp + 160], xmm0
   2013a:      	movdqu	xmm0, xmmword ptr [rsp + 696]
   20143:      	movdqu	xmmword ptr [rsp + 176], xmm0
   2014c:      	mov	rax, qword ptr [rsp + 160]
   20154:      	mov	r9, qword ptr [rsp + 168]
   2015c:      	mov	r8, qword ptr [rsp + 176]
   20164:      	mov	rsi, qword ptr [rsp + 184]
   2016c:      	mov	edi, eax
   2016e:      	and	edi, 255
   20174:      	cmp	edi, 6
   20177:      	je	0x20a63 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb63>
   2017d:      	lea	rdi, [rsp + 648]
   20185:      	lea	rdx, [rsp + 424]
   2018d:      	mov	qword ptr [rsp + 424], r14
   20195:      	mov	qword ptr [rsp + 432], r15
   2019d:      	mov	qword ptr [rsp + 440], rbp
   201a5:      	lea	rcx, [rsp + 616]
   201ad:      	mov	qword ptr [rsp + 616], rax
   201b5:      	mov	qword ptr [rsp + 624], r9
   201bd:      	mov	qword ptr [rsp + 632], r8
   201c5:      	mov	qword ptr [rsp + 640], rsi
   201cd:      	lea	rbx, [rsp + 496]
   201d5:      	mov	rsi, rbx
   201d8:      	call	0x20c80 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value>>::insert>
   201dd:      	cmp	byte ptr [rsp + 648], 6
   201e5:      	je	0x20234 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x334>
   201e7:      	lea	rdi, [rsp + 744]
   201ef:      	mov	rax, qword ptr [rsp + 648]
   201f7:      	mov	qword ptr [rsp + 744], rax
   201ff:      	mov	rax, qword ptr [rsp + 656]
   20207:      	mov	qword ptr [rsp + 752], rax
   2020f:      	mov	rax, qword ptr [rsp + 664]
   20217:      	mov	qword ptr [rsp + 760], rax
   2021f:      	mov	rax, qword ptr [rsp + 672]
   20227:      	mov	qword ptr [rsp + 768], rax
   2022f:      	call	0x1a740 <core::ptr::drop_in_place::<serde_json::value::Value>>
   20234:      	mov	qword ptr [rsp + 16], 0
   2023d:      	mov	qword ptr [rsp], 0
   20245:      	xor	ebp, ebp
   20247:      	mov	qword ptr [rsp + 8], 0
   20250:      	lea	rdi, [rsp + 192]
   20258:      	mov	rsi, r13
   2025b:      	call	0x1ab80 <<serde_json::de::MapAccess<_> as serde_core::de::MapAccess>::next_key_seed::has_next_key::<serde_json::read::StrRead>>
   20260:      	movzx	eax, byte ptr [rsp + 192]
   20268:      	test	eax, eax
   2026a:      	jne	0x207f9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8f9>
   20270:      	movzx	eax, byte ptr [rsp + 193]
   20278:      	test	eax, eax
   2027a:      	jne	0x203b7 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4b7>
   20280:      	movabs	rax, -9223372036854775808
   2028a:      	nop	word ptr [rax + rax]
   20290:      	mov	rcx, qword ptr [rsp + 144]
   20298:      	mov	r14, qword ptr [rsp + 152]
   202a0:      	mov	rsi, qword ptr [rsp + 160]
   202a8:      	mov	r10, qword ptr [rsp + 168]
   202b0:      	mov	r8, qword ptr [rsp + 176]
   202b8:      	mov	r9, qword ptr [rsp + 184]
   202c0:      	movabs	r12, -9223372036854775807
   202ca:      	cmp	rax, r12
   202cd:      	je	0x20a46 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb46>
   202d3:      	movabs	r15, -9223372036854775808
   202dd:      	cmp	rax, r15
   202e0:      	je	0x209f2 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xaf2>
   202e6:      	lea	rdi, [rsp + 584]
   202ee:      	lea	rdx, [rsp + 400]
   202f6:      	mov	qword ptr [rsp + 400], rax
   202fe:      	mov	qword ptr [rsp + 408], rcx
   20306:      	mov	qword ptr [rsp + 416], r14
   2030e:      	lea	rcx, [rsp + 552]
   20316:      	mov	qword ptr [rsp + 552], rsi
   2031e:      	mov	qword ptr [rsp + 560], r10
   20326:      	mov	qword ptr [rsp + 568], r8
   2032e:      	mov	qword ptr [rsp + 576], r9
   20336:      	mov	rsi, rbx
   20339:      	call	0x20c80 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value>>::insert>
   2033e:      	movzx	eax, byte ptr [rsp + 584]
   20346:      	cmp	eax, 6
   20349:      	jne	0x20814 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x914>
   2034f:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20354:      	add	qword ptr [rbx + 40], 1
   20359:      	mov	qword ptr [rsp + 184], 0
   20365:      	jmp	0x20107 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x207>
   2036a:      	lea	rsi, [rsp + 448]
   20372:      	mov	qword ptr [rsp + 448], 3
   2037e:      	movdqu	xmm0, xmmword ptr [rsp + 168]
   20387:      	movdqu	xmmword ptr [rsp + 456], xmm0
   20390:      	jmp	0x200f7 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x1f7>
   20395:      	mov	rax, qword ptr [rsp + 216]
   2039d:      	jmp	0x200ff <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x1ff>
   203a2:      	mov	qword ptr [rsp + 168], rax
   203aa:      	mov	byte ptr [rsp + 160], 6
   203b2:      	jmp	0x2014c <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x24c>
   203b7:      	mov	rdx, qword ptr [rsp + 240]
   203bf:      	lea	rsi, [rdx + 24]
   203c3:      	add	qword ptr [rdx + 40], 1
   203c8:      	mov	qword ptr [rdx + 16], 0
   203d0:      	lea	rdi, [rsp + 304]
   203d8:      	call	0x23f60 <<serde_json::read::StrRead as serde_json::read::Read>::parse_str>
   203dd:      	cmp	qword ptr [rsp + 304], 2
   203e6:      	je	0x2058d <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x68d>
   203ec:      	mov	rax, qword ptr [rsp + 304]
   203f4:      	mov	r14, qword ptr [rsp + 312]
   203fc:      	mov	r15, qword ptr [rsp + 320]
   20404:      	test	rax, rax
   20407:      	jne	0x20523 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x623>
   2040d:      	mov	ecx, 1
   20412:      	lea	rdi, [rsp + 280]
   2041a:      	xor	edx, edx
   2041c:      	and	edx, 1
   2041f:      	mov	rsi, r15
   20422:      	mov	r8d, ecx
   20425:      	call	0x1fde0 <<alloc::raw_vec::RawVecInner>::try_allocate_in>
   2042a:      	mov	rax, qword ptr [rsp + 280]
   20432:      	test	rax, rax
   20435:      	jne	0x20aa3 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xba3>
   2043b:      	mov	rax, qword ptr [rsp + 288]
   20443:      	mov	rdi, qword ptr [rsp + 296]
   2044b:      	mov	qword ptr [rsp], rdi
   2044f:      	cmp	r15, 16
   20453:      	ja	0x20510 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x610>
   20459:      	cmp	r15, 8
   2045d:      	jae	0x204f4 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5f4>
   20463:      	cmp	r15, 4
   20467:      	jae	0x204e0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5e0>
   20469:      	test	r15, r15
   2046c:      	je	0x204da <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5da>
   2046e:      	mov	rdx, r15
   20471:      	shr	rdx
   20474:      	movzx	esi, byte ptr [r14]
   20478:      	movzx	ecx, byte ptr [r14 + rdx]
   2047d:      	movzx	r8d, byte ptr [r14 + r15 - 1]
   20483:      	mov	byte ptr [rdi], sil
   20486:      	mov	byte ptr [rdi + rdx], cl
   20489:      	mov	byte ptr [rdi + r15 - 1], r8b
   2048e:      	mov	r14, rax
   20491:      	mov	qword ptr [rsp + 96], r15
   20496:      	mov	rdx, qword ptr [rsp + 96]
   2049b:      	movabs	r15, -9223372036854775808
   204a5:      	cmp	r14, r15
   204a8:      	jne	0x205a8 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6a8>
   204ae:      	mov	rcx, qword ptr [rsp]
   204b2:      	mov	rax, rcx
   204b5:      	mov	qword ptr [rsp + 144], rax
   204bd:      	movabs	rax, -9223372036854775807
   204c7:      	mov	qword ptr [rsp], rdx
   204cb:      	mov	qword ptr [rsp + 8], rcx
   204d0:      	mov	qword ptr [rsp + 16], r14
   204d5:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   204da:      	mov	r14, rax
   204dd:      	jmp	0x20491 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x591>
   204df:      	nop
   204e0:      	mov	edx, dword ptr [r14]
   204e3:      	mov	esi, dword ptr [r14 + r15 - 4]
   204e8:      	mov	dword ptr [rdi], edx
   204ea:      	mov	dword ptr [rdi + r15 - 4], esi
   204ef:      	mov	r14, rax
   204f2:      	jmp	0x20491 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x591>
   204f4:      	mov	rdx, qword ptr [r14]
   204f7:      	mov	rsi, qword ptr [r14 + r15 - 8]
   204fc:      	mov	qword ptr [rdi], rdx
   204ff:      	mov	qword ptr [rdi + r15 - 8], rsi
   20504:      	mov	r14, rax
   20507:      	jmp	0x20491 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x591>
   20509:      	nop	dword ptr [rax]
   20510:      	mov	rsi, r14
   20513:      	mov	rdx, r15
   20516:      	mov	r14, rax
   20519:      	call	0x64f40 <memcpy@plt>
   2051e:      	jmp	0x20491 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x591>
   20523:      	mov	ecx, 1
   20528:      	lea	rdi, [rsp + 256]
   20530:      	xor	edx, edx
   20532:      	and	edx, 1
   20535:      	mov	rsi, r15
   20538:      	mov	r8d, ecx
   2053b:      	call	0x1fde0 <<alloc::raw_vec::RawVecInner>::try_allocate_in>
   20540:      	mov	rax, qword ptr [rsp + 256]
   20548:      	test	rax, rax
   2054b:      	jne	0x20ab8 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xbb8>
   20551:      	mov	rax, qword ptr [rsp + 264]
   20559:      	mov	rdi, qword ptr [rsp + 272]
   20561:      	mov	qword ptr [rsp], rdi
   20565:      	cmp	r15, 16
   20569:      	ja	0x20510 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x610>
   2056b:      	cmp	r15, 8
   2056f:      	jae	0x204f4 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5f4>
   20571:      	cmp	r15, 4
   20575:      	jae	0x204e0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5e0>
   2057b:      	test	r15, r15
   2057e:      	je	0x20585 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x685>
   20580:      	jmp	0x2046e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x56e>
   20585:      	mov	r14, rax
   20588:      	jmp	0x20491 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x591>
   2058d:      	mov	rcx, qword ptr [rsp + 312]
   20595:      	movabs	r14, -9223372036854775808
   2059f:      	mov	qword ptr [rsp], rcx
   205a3:      	jmp	0x20496 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x596>
   205a8:      	movabs	r8, -9223372036854775807
   205b2:      	cmp	r14, r8
   205b5:      	jne	0x205bc <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6bc>
   205b7:      	jmp	0x204ae <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5ae>
   205bc:      	mov	rdi, qword ptr [rsp + 240]
   205c4:      	xor	eax, eax
   205c6:      	mov	esi, 1
   205cb:      	nop	dword ptr [rax + rax]
   205d0:      	mov	r9, qword ptr [rdi + 40]
   205d4:      	mov	r10, qword ptr [rdi + 24]
   205d8:      	mov	rbp, qword ptr [rdi + 32]
   205dc:      	cmp	r9, rbp
   205df:      	jb	0x206fb <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x7fb>
   205e5:      	mov	r10, rax
   205e8:      	mov	rbp, rax
   205eb:      	nop	dword ptr [rax + rax]
   205f0:      	cmp	r10, 1
   205f4:      	je	0x20708 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x808>
   205fa:      	nop	word ptr [rax + rax]
   20600:      	test	r10d, r10d
   20603:      	je	0x20747 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x847>
   20609:      	cmp	ebp, 58
   2060c:      	je	0x20732 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x832>
   20612:      	lea	rsi, [rsp + 352]
   2061a:      	mov	qword ptr [rsp + 352], 6
   20626:      	movdqu	xmm0, xmmword ptr [rsp + 56]
   2062c:      	movdqu	xmmword ptr [rsp + 360], xmm0
   20635:      	call	0x1b850 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   2063a:      	mov	qword ptr [rsp + 72], rax
   2063f:      	nop
   20640:      	mov	qword ptr [rsp + 16], r14
   20645:      	mov	r14, rdx
   20648:      	mov	rbp, rdi
   2064b:      	mov	r12, qword ptr [rsp]
   2064f:      	nop
   20650:      	mov	rax, qword ptr [rsp + 72]
   20655:      	test	rax, rax
   20658:      	jne	0x20788 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x888>
   2065e:      	lea	rdi, [rsp + 520]
   20666:      	mov	rsi, rbp
   20669:      	call	0x1ad40 <<&mut serde_json::de::Deserializer<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor>>
   2066e:      	movdqu	xmm0, xmmword ptr [rsp + 520]
   20677:      	movdqu	xmmword ptr [rsp + 104], xmm0
   2067d:      	movdqu	xmm0, xmmword ptr [rsp + 536]
   20686:      	movdqu	xmmword ptr [rsp + 120], xmm0
   2068c:      	nop	dword ptr [rax]
   20690:      	mov	rax, qword ptr [rsp + 104]
   20695:      	mov	rcx, qword ptr [rsp + 112]
   2069a:      	mov	rdx, qword ptr [rsp + 120]
   2069f:      	mov	rsi, qword ptr [rsp + 128]
   206a7:      	mov	edi, eax
   206a9:      	and	edi, 255
   206af:      	cmp	edi, 6
   206b2:      	je	0x20797 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x897>
   206b8:      	mov	qword ptr [rsp + 144], r12
   206c0:      	mov	qword ptr [rsp + 152], r14
   206c8:      	mov	qword ptr [rsp + 160], rax
   206d0:      	mov	qword ptr [rsp + 168], rcx
   206d8:      	mov	qword ptr [rsp + 176], rdx
   206e0:      	mov	qword ptr [rsp + 184], rsi
   206e8:      	mov	qword ptr [rsp], r14
   206ec:      	mov	qword ptr [rsp + 8], r12
   206f1:      	mov	rax, qword ptr [rsp + 16]
   206f6:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   206fb:      	movzx	ebp, byte ptr [r10 + r9]
   20700:      	mov	r10, rsi
   20703:      	jmp	0x205f0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6f0>
   20708:      	lea	rcx, [rbp - 9]
   2070c:      	cmp	rcx, 64
   20710:      	jae	0x20600 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x700>
   20716:      	mov	r12d, 8388627
   2071c:      	bt	r12, rcx
   20720:      	jae	0x20600 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x700>
   20726:      	inc	r9
   20729:      	mov	qword ptr [rdi + 40], r9
   2072d:      	jmp	0x205d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6d0>
   20732:      	inc	r9
   20735:      	mov	qword ptr [rdi + 40], r9
   20739:      	mov	qword ptr [rsp + 72], 0
   20742:      	jmp	0x20640 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x740>
   20747:      	mov	r12, qword ptr [rsp]
   2074b:      	lea	rsi, [rsp + 328]
   20753:      	mov	qword ptr [rsp + 328], 3
   2075f:      	movdqu	xmm0, xmmword ptr [rsp + 56]
   20765:      	movdqu	xmmword ptr [rsp + 336], xmm0
   2076e:      	call	0x1b850 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   20773:      	mov	qword ptr [rsp + 72], rax
   20778:      	mov	qword ptr [rsp + 16], r14
   2077d:      	mov	r14, rdx
   20780:      	mov	rbp, rdi
   20783:      	jmp	0x20650 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x750>
   20788:      	mov	qword ptr [rsp + 112], rax
   2078d:      	mov	byte ptr [rsp + 104], 6
   20792:      	jmp	0x20690 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x790>
   20797:      	mov	qword ptr [rsp + 144], rcx
   2079f:      	movabs	rax, -9223372036854775807
   207a9:      	mov	rsi, qword ptr [rsp + 16]
   207ae:      	test	rsi, rsi
   207b1:      	jne	0x207ce <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8ce>
   207b3:      	nop	word ptr [rax + rax]
   207bc:      	nop	dword ptr [rax]
   207c0:      	mov	qword ptr [rsp], r14
   207c4:      	mov	qword ptr [rsp + 8], r12
   207c9:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   207ce:      	mov	edx, 1
   207d3:      	test	edx, edx
   207d5:      	jne	0x207d9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8d9>
   207d7:      	jmp	0x207c0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8c0>
   207d9:      	mov	rdi, r12
   207dc:      	call	0x21d80 <__rustc::__rust_dealloc>
   207e1:      	mov	qword ptr [rsp], r14
   207e5:      	mov	qword ptr [rsp + 8], r12
   207ea:      	movabs	rax, -9223372036854775807
   207f4:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   207f9:      	mov	rax, qword ptr [rsp + 200]
   20801:      	mov	rdx, qword ptr [rsp]
   20805:      	mov	rcx, qword ptr [rsp + 8]
   2080a:      	mov	r14, qword ptr [rsp + 16]
   2080f:      	jmp	0x204b5 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5b5>
   20814:      	lea	rcx, [rsp + 712]
   2081c:      	mov	rdx, qword ptr [rsp + 584]
   20824:      	mov	qword ptr [rsp + 712], rdx
   2082c:      	mov	rdx, qword ptr [rsp + 592]
   20834:      	mov	qword ptr [rsp + 720], rdx
   2083c:      	mov	rdx, qword ptr [rsp + 600]
   20844:      	mov	qword ptr [rsp + 728], rdx
   2084c:      	mov	rdx, qword ptr [rsp + 608]
   20854:      	mov	qword ptr [rsp + 736], rdx
   2085c:      	cmp	rax, 64
   20860:      	jae	0x20872 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x972>
   20862:      	mov	edx, 7
   20867:      	bt	rdx, rax
   2086b:      	jae	0x20872 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x972>
   2086d:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20872:      	cmp	rax, 3
   20876:      	je	0x209ca <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xaca>
   2087c:      	cmp	rax, 4
   20880:      	jne	0x208a1 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x9a1>
   20882:      	lea	rdi, [rcx + 8]
   20886:      	call	0x21a40 <<alloc::vec::Vec<serde_json::value::Value> as core::ops::drop::Drop>::drop>
   2088b:      	mov	rsi, qword ptr [rsp + 720]
   20893:      	test	rsi, rsi
   20896:      	jne	0x2098d <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa8d>
   2089c:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   208a1:      	mov	rax, qword ptr [rsp + 720]
   208a9:      	mov	rcx, qword ptr [rsp + 728]
   208b1:      	mov	rdx, qword ptr [rsp + 736]
   208b9:      	test	rax, rax
   208bc:      	jne	0x20933 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa33>
   208be:      	mov	rax, qword ptr [rsp + 48]
   208c3:      	mov	rcx, qword ptr [rsp + 56]
   208c8:      	mov	rdx, qword ptr [rsp + 64]
   208cd:      	mov	qword ptr [rsp + 808], 0
   208d9:      	mov	qword ptr [rsp + 816], rax
   208e1:      	mov	qword ptr [rsp + 824], rcx
   208e9:      	mov	qword ptr [rsp + 832], rdx
   208f1:      	mov	qword ptr [rsp + 840], 0
   208fd:      	mov	qword ptr [rsp + 848], rax
   20905:      	mov	qword ptr [rsp + 856], rcx
   2090d:      	mov	qword ptr [rsp + 864], rdx
   20915:      	mov	qword ptr [rsp + 872], 0
   20921:      	lea	rdi, [rsp + 808]
   20929:      	call	0x20f80 <<alloc::collections::btree::map::IntoIter<alloc::string::String, serde_json::value::Value> as core::ops::drop::Drop>::drop>
   2092e:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20933:      	mov	qword ptr [rsp + 808], 1
   2093f:      	mov	qword ptr [rsp + 816], 0
   2094b:      	mov	qword ptr [rsp + 824], rax
   20953:      	mov	qword ptr [rsp + 832], rcx
   2095b:      	mov	qword ptr [rsp + 840], 1
   20967:      	mov	qword ptr [rsp + 848], 0
   20973:      	mov	qword ptr [rsp + 856], rax
   2097b:      	mov	qword ptr [rsp + 864], rcx
   20983:      	mov	qword ptr [rsp + 872], rdx
   2098b:      	jmp	0x20921 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa21>
   2098d:      	shl	rsi, 5
   20991:      	mov	edx, 8
   20996:      	mov	rdi, qword ptr [rsp + 728]
   2099e:      	test	edx, edx
   209a0:      	jne	0x209a7 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xaa7>
   209a2:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209a7:      	test	rsi, rsi
   209aa:      	jne	0x209c0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xac0>
   209ac:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209b1:      	nop	word ptr [rax + rax]
   209ba:      	nop	word ptr [rax + rax]
   209c0:      	call	0x21d80 <__rustc::__rust_dealloc>
   209c5:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209ca:      	mov	rsi, qword ptr [rsp + 720]
   209d2:      	test	rsi, rsi
   209d5:      	jne	0x209dc <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xadc>
   209d7:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209dc:      	mov	edx, 1
   209e1:      	mov	rdi, qword ptr [rsp + 728]
   209e9:      	test	edx, edx
   209eb:      	jne	0x209c0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xac0>
   209ed:      	jmp	0x20250 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209f2:      	mov	rax, qword ptr [rsp + 512]
   209fa:      	mov	ecx, dword ptr [rsp + 41]
   209fe:      	movzx	edx, word ptr [rsp + 45]
   20a03:      	movzx	esi, byte ptr [rsp + 47]
   20a08:      	mov	byte ptr [rsp + 776], 5
   20a10:      	mov	dword ptr [rsp + 777], ecx
   20a17:      	mov	word ptr [rsp + 781], dx
   20a1f:      	mov	byte ptr [rsp + 783], sil
   20a27:      	movdqu	xmm0, xmmword ptr [rsp + 496]
   20a30:      	movdqu	xmmword ptr [rsp + 784], xmm0
   20a39:      	mov	qword ptr [rsp + 800], rax
   20a41:      	jmp	0x1ffb9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20a46:      	mov	qword ptr [rsp + 784], rcx
   20a4e:      	mov	byte ptr [rsp + 776], 6
   20a56:      	mov	rdi, rbx
   20a59:      	call	0x20ee0 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value> as core::ops::drop::Drop>::drop>
   20a5e:      	jmp	0x1ffb9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20a63:      	lea	rbx, [rsp + 496]
   20a6b:      	mov	qword ptr [rsp + 784], r9
   20a73:      	mov	byte ptr [rsp + 776], 6
   20a7b:      	test	r14, r14
   20a7e:      	je	0x20a56 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb56>
   20a80:      	mov	edx, 1
   20a85:      	test	edx, edx
   20a87:      	je	0x20a56 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb56>
   20a89:      	mov	rdi, r15
   20a8c:      	mov	rsi, r14
   20a8f:      	call	0x21d80 <__rustc::__rust_dealloc>
   20a94:      	jmp	0x20a56 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb56>
   20a96:      	mov	r15, qword ptr [rsp + 232]
   20a9e:      	jmp	0x2003e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x13e>
   20aa3:      	mov	rdi, qword ptr [rsp + 288]
   20aab:      	mov	rsi, qword ptr [rsp + 296]
   20ab3:      	call	0x603cb <alloc::raw_vec::handle_error::hfa86a3a4628bd209>
   20ab8:      	mov	rdi, qword ptr [rsp + 264]
   20ac0:      	mov	rsi, qword ptr [rsp + 272]
   20ac8:      	call	0x603cb <alloc::raw_vec::handle_error::hfa86a3a4628bd209>
   20acd:      	mov	rdi, rbp
   20ad0:      	mov	rdx, qword ptr [rsp]
   20ad4:      	mov	r12, qword ptr [rsp + 8]
   20ad9:      	mov	r14, qword ptr [rsp + 16]
   20ade:      	jmp	0x2074b <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x84b>
