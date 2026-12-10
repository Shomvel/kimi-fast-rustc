
/Users/shom/Downloads/kfrc-carry-validation-1210/actual-main/main/serde_json/driver:	file format elf64-x86-64

Disassembly of section .text:

000000000001ff40 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>>:
   1ff40:      	push	rbx
   1ff41:      	push	rbp
   1ff42:      	push	r12
   1ff44:      	push	r13
   1ff46:      	push	r14
   1ff48:      	push	r15
   1ff4a:      	sub	rsp, 888
   1ff51:      	mov	qword ptr [rsp + 24], rdi
   1ff56:      	and	edx, 1
   1ff59:      	lea	r13, [rsp + 240]
   1ff61:      	mov	qword ptr [rsp + 240], rsi
   1ff69:      	mov	byte ptr [rsp + 248], dl
   1ff70:      	lea	rdi, [rsp + 224]
   1ff78:      	mov	rsi, r13
   1ff7b:      	call	0x1abc0 <<serde_json::de::MapAccess<_> as serde_core::de::MapAccess>::next_key_seed::has_next_key::<serde_json::read::StrRead>>
   1ff80:      	movzx	eax, byte ptr [rsp + 224]
   1ff88:      	test	eax, eax
   1ff8a:      	jne	0x20ac6 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb86>
   1ff90:      	movzx	eax, byte ptr [rsp + 225]
   1ff98:      	test	eax, eax
   1ff9a:      	jne	0x20042 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x102>
   1ffa0:      	mov	eax, dword ptr [rsp + 161]
   1ffa7:      	movzx	ecx, word ptr [rsp + 165]
   1ffaf:      	movzx	edx, byte ptr [rsp + 167]
   1ffb7:      	mov	byte ptr [rsp + 776], 5
   1ffbf:      	mov	dword ptr [rsp + 777], eax
   1ffc6:      	mov	word ptr [rsp + 781], cx
   1ffce:      	mov	byte ptr [rsp + 783], dl
   1ffd5:      	mov	qword ptr [rsp + 784], 0
   1ffe1:      	mov	qword ptr [rsp + 792], 0
   1ffed:      	mov	qword ptr [rsp + 800], 0
   1fff9:      	mov	rax, qword ptr [rsp + 776]
   20001:      	mov	rdi, qword ptr [rsp + 24]
   20006:      	mov	qword ptr [rdi], rax
   20009:      	mov	rax, qword ptr [rsp + 784]
   20011:      	mov	qword ptr [rdi + 8], rax
   20015:      	mov	rax, qword ptr [rsp + 792]
   2001d:      	mov	qword ptr [rdi + 16], rax
   20021:      	mov	rax, qword ptr [rsp + 800]
   20029:      	mov	qword ptr [rdi + 24], rax
   2002d:      	mov	rax, rdi
   20030:      	add	rsp, 888
   20037:      	pop	r15
   20039:      	pop	r14
   2003b:      	pop	r13
   2003d:      	pop	r12
   2003f:      	pop	rbp
   20040:      	pop	rbx
   20041:      	ret
   20042:      	mov	rsi, qword ptr [rsp + 240]
   2004a:      	lea	rdi, [rsp + 376]
   20052:      	call	0x20b20 <<serde_json::de::MapKey<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<serde_json::value::de::KeyClassifier>>
   20057:      	mov	r14, qword ptr [rsp + 376]
   2005f:      	mov	r15, qword ptr [rsp + 384]
   20067:      	mov	rbp, qword ptr [rsp + 392]
   2006f:      	movabs	rax, -9223372036854775808
   20079:      	cmp	r14, rax
   2007c:      	jne	0x20093 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x153>
   2007e:      	mov	qword ptr [rsp + 784], r15
   20086:      	mov	byte ptr [rsp + 776], 6
   2008e:      	jmp	0x1fff9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20093:      	movabs	rcx, -9223372036854775807
   2009d:      	cmp	r14, rcx
   200a0:      	jne	0x200a4 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x164>
   200a2:      	jmp	0x2007e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x13e>
   200a4:      	mov	qword ptr [rsp + 496], 0
   200b0:      	mov	qword ptr [rsp + 504], 0
   200bc:      	mov	qword ptr [rsp + 512], 0
   200c8:      	mov	rsi, qword ptr [rsp + 240]
   200d0:      	lea	rdi, [rsp + 208]
   200d8:      	mov	rbx, rsi
   200db:      	call	0x1c280 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::parse_whitespace>
   200e0:      	movzx	eax, byte ptr [rsp + 208]
   200e8:      	test	eax, eax
   200ea:      	jne	0x2041d <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4dd>
   200f0:      	movzx	eax, byte ptr [rsp + 209]
   200f8:      	movzx	ecx, byte ptr [rsp + 210]
   20100:      	test	eax, eax
   20102:      	je	0x203f2 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4b2>
   20108:      	cmp	ecx, 58
   2010b:      	je	0x203dc <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x49c>
   20111:      	lea	rsi, [rsp + 472]
   20119:      	mov	qword ptr [rsp + 472], 6
   20125:      	movdqu	xmm0, xmmword ptr [rsp + 168]
   2012e:      	movdqu	xmmword ptr [rsp + 480], xmm0
   20137:      	mov	rdi, rbx
   2013a:      	call	0x1b890 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   2013f:      	mov	qword ptr [rsp + 184], rax
   20147:      	mov	rax, qword ptr [rsp + 184]
   2014f:      	test	rax, rax
   20152:      	jne	0x2042a <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4ea>
   20158:      	lea	rdi, [rsp + 680]
   20160:      	mov	rsi, rbx
   20163:      	call	0x1ad80 <<&mut serde_json::de::Deserializer<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor>>
   20168:      	movdqu	xmm0, xmmword ptr [rsp + 680]
   20171:      	movdqu	xmmword ptr [rsp + 160], xmm0
   2017a:      	movdqu	xmm0, xmmword ptr [rsp + 696]
   20183:      	movdqu	xmmword ptr [rsp + 176], xmm0
   2018c:      	mov	rax, qword ptr [rsp + 160]
   20194:      	mov	r9, qword ptr [rsp + 168]
   2019c:      	mov	r8, qword ptr [rsp + 176]
   201a4:      	mov	rsi, qword ptr [rsp + 184]
   201ac:      	mov	edi, eax
   201ae:      	and	edi, 255
   201b4:      	cmp	edi, 6
   201b7:      	je	0x20a93 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb53>
   201bd:      	lea	rbx, [rsp + 744]
   201c5:      	lea	rdx, [rsp + 424]
   201cd:      	mov	qword ptr [rsp + 424], r14
   201d5:      	mov	qword ptr [rsp + 432], r15
   201dd:      	mov	qword ptr [rsp + 440], rbp
   201e5:      	lea	rcx, [rsp + 616]
   201ed:      	mov	qword ptr [rsp + 616], rax
   201f5:      	mov	qword ptr [rsp + 624], r9
   201fd:      	mov	qword ptr [rsp + 632], r8
   20205:      	mov	qword ptr [rsp + 640], rsi
   2020d:      	lea	rdi, [rsp + 648]
   20215:      	lea	rbp, [rsp + 496]
   2021d:      	mov	rsi, rbp
   20220:      	call	0x20cc0 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value>>::insert>
   20225:      	mov	rax, qword ptr [rsp + 648]
   2022d:      	mov	qword ptr [rsp + 744], rax
   20235:      	mov	rax, qword ptr [rsp + 656]
   2023d:      	mov	qword ptr [rsp + 752], rax
   20245:      	mov	rax, qword ptr [rsp + 664]
   2024d:      	mov	qword ptr [rsp + 760], rax
   20255:      	mov	rax, qword ptr [rsp + 672]
   2025d:      	mov	qword ptr [rsp + 768], rax
   20265:      	cmp	byte ptr [rsp + 744], 6
   2026d:      	je	0x20277 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x337>
   2026f:      	mov	rdi, rbx
   20272:      	call	0x1a740 <core::ptr::drop_in_place::<serde_json::value::Value>>
   20277:      	mov	qword ptr [rsp + 16], 0
   20280:      	mov	qword ptr [rsp], 0
   20288:      	xor	r15d, r15d
   2028b:      	mov	qword ptr [rsp + 8], r15
   20290:      	lea	rdi, [rsp + 192]
   20298:      	mov	rsi, r13
   2029b:      	call	0x1abc0 <<serde_json::de::MapAccess<_> as serde_core::de::MapAccess>::next_key_seed::has_next_key::<serde_json::read::StrRead>>
   202a0:      	movzx	eax, byte ptr [rsp + 192]
   202a8:      	test	eax, eax
   202aa:      	jne	0x20879 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x939>
   202b0:      	movzx	eax, byte ptr [rsp + 193]
   202b8:      	test	eax, eax
   202ba:      	jne	0x2043f <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x4ff>
   202c0:      	movabs	rax, -9223372036854775808
   202ca:      	nop	word ptr [rax + rax]
   202d0:      	mov	rcx, qword ptr [rsp + 144]
   202d8:      	mov	r10, qword ptr [rsp + 152]
   202e0:      	mov	rsi, qword ptr [rsp + 160]
   202e8:      	mov	rdi, qword ptr [rsp + 168]
   202f0:      	mov	r8, qword ptr [rsp + 176]
   202f8:      	mov	r9, qword ptr [rsp + 184]
   20300:      	movabs	r12, -9223372036854775807
   2030a:      	cmp	rax, r12
   2030d:      	je	0x20a76 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb36>
   20313:      	movabs	r14, -9223372036854775808
   2031d:      	cmp	rax, r14
   20320:      	je	0x20a22 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xae2>
   20326:      	lea	rbx, [rsp + 712]
   2032e:      	lea	rdx, [rsp + 400]
   20336:      	mov	qword ptr [rsp + 400], rax
   2033e:      	mov	qword ptr [rsp + 408], rcx
   20346:      	mov	qword ptr [rsp + 416], r10
   2034e:      	lea	rcx, [rsp + 552]
   20356:      	mov	qword ptr [rsp + 552], rsi
   2035e:      	mov	qword ptr [rsp + 560], rdi
   20366:      	mov	qword ptr [rsp + 568], r8
   2036e:      	mov	qword ptr [rsp + 576], r9
   20376:      	lea	rdi, [rsp + 584]
   2037e:      	mov	rsi, rbp
   20381:      	call	0x20cc0 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value>>::insert>
   20386:      	mov	rax, qword ptr [rsp + 584]
   2038e:      	mov	qword ptr [rsp + 712], rax
   20396:      	mov	rax, qword ptr [rsp + 592]
   2039e:      	mov	qword ptr [rsp + 720], rax
   203a6:      	mov	rax, qword ptr [rsp + 600]
   203ae:      	mov	qword ptr [rsp + 728], rax
   203b6:      	mov	rax, qword ptr [rsp + 608]
   203be:      	mov	qword ptr [rsp + 736], rax
   203c6:      	movzx	eax, byte ptr [rsp + 712]
   203ce:      	cmp	eax, 6
   203d1:      	jne	0x20894 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x954>
   203d7:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   203dc:      	add	qword ptr [rbx + 40], 1
   203e1:      	mov	qword ptr [rsp + 184], 0
   203ed:      	jmp	0x20147 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x207>
   203f2:      	lea	rsi, [rsp + 448]
   203fa:      	mov	qword ptr [rsp + 448], 3
   20406:      	movdqu	xmm0, xmmword ptr [rsp + 168]
   2040f:      	movdqu	xmmword ptr [rsp + 456], xmm0
   20418:      	jmp	0x20137 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x1f7>
   2041d:      	mov	rax, qword ptr [rsp + 216]
   20425:      	jmp	0x2013f <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x1ff>
   2042a:      	mov	qword ptr [rsp + 168], rax
   20432:      	mov	byte ptr [rsp + 160], 6
   2043a:      	jmp	0x2018c <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x24c>
   2043f:      	mov	rdx, qword ptr [rsp + 240]
   20447:      	lea	rsi, [rdx + 24]
   2044b:      	add	qword ptr [rdx + 40], 1
   20450:      	mov	qword ptr [rdx + 16], 0
   20458:      	lea	rdi, [rsp + 304]
   20460:      	call	0x23fa0 <<serde_json::read::StrRead as serde_json::read::Read>::parse_str>
   20465:      	cmp	qword ptr [rsp + 304], 2
   2046e:      	je	0x2060d <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6cd>
   20474:      	mov	rax, qword ptr [rsp + 304]
   2047c:      	mov	rbx, qword ptr [rsp + 312]
   20484:      	mov	r14, qword ptr [rsp + 320]
   2048c:      	test	rax, rax
   2048f:      	jne	0x205a3 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x663>
   20495:      	mov	ecx, 1
   2049a:      	lea	rdi, [rsp + 280]
   204a2:      	xor	edx, edx
   204a4:      	and	edx, 1
   204a7:      	mov	rsi, r14
   204aa:      	mov	r8d, ecx
   204ad:      	call	0x1fe20 <<alloc::raw_vec::RawVecInner>::try_allocate_in>
   204b2:      	mov	rax, qword ptr [rsp + 280]
   204ba:      	test	rax, rax
   204bd:      	jne	0x20ad3 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb93>
   204c3:      	mov	rax, qword ptr [rsp + 288]
   204cb:      	mov	rdi, qword ptr [rsp + 296]
   204d3:      	mov	qword ptr [rsp], rdi
   204d7:      	cmp	r14, 16
   204db:      	ja	0x20590 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x650>
   204e1:      	cmp	r14, 8
   204e5:      	jae	0x20578 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x638>
   204eb:      	cmp	r14, 4
   204ef:      	jae	0x20565 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x625>
   204f1:      	test	r14, r14
   204f4:      	je	0x20560 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x620>
   204f6:      	mov	rdx, r14
   204f9:      	shr	rdx
   204fc:      	movzx	esi, byte ptr [rbx]
   204ff:      	movzx	ecx, byte ptr [rbx + rdx]
   20503:      	movzx	r8d, byte ptr [rbx + r14 - 1]
   20509:      	mov	byte ptr [rdi], sil
   2050c:      	mov	byte ptr [rdi + rdx], cl
   2050f:      	mov	byte ptr [rdi + r14 - 1], r8b
   20514:      	mov	rbx, rax
   20517:      	mov	qword ptr [rsp + 96], r14
   2051c:      	mov	rdx, qword ptr [rsp + 96]
   20521:      	movabs	r14, -9223372036854775808
   2052b:      	cmp	rbx, r14
   2052e:      	jne	0x20628 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6e8>
   20534:      	mov	rcx, qword ptr [rsp]
   20538:      	mov	rax, rcx
   2053b:      	mov	qword ptr [rsp + 144], rax
   20543:      	movabs	rax, -9223372036854775807
   2054d:      	mov	qword ptr [rsp], rdx
   20551:      	mov	qword ptr [rsp + 8], rcx
   20556:      	mov	qword ptr [rsp + 16], rbx
   2055b:      	jmp	0x202d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   20560:      	mov	rbx, rax
   20563:      	jmp	0x20517 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5d7>
   20565:      	mov	edx, dword ptr [rbx]
   20567:      	mov	esi, dword ptr [rbx + r14 - 4]
   2056c:      	mov	dword ptr [rdi], edx
   2056e:      	mov	dword ptr [rdi + r14 - 4], esi
   20573:      	mov	rbx, rax
   20576:      	jmp	0x20517 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5d7>
   20578:      	mov	rdx, qword ptr [rbx]
   2057b:      	mov	rsi, qword ptr [rbx + r14 - 8]
   20580:      	mov	qword ptr [rdi], rdx
   20583:      	mov	qword ptr [rdi + r14 - 8], rsi
   20588:      	mov	rbx, rax
   2058b:      	jmp	0x20517 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5d7>
   2058d:      	nop	dword ptr [rax]
   20590:      	mov	rsi, rbx
   20593:      	mov	rdx, r14
   20596:      	mov	rbx, rax
   20599:      	call	0x64f80 <memcpy@plt>
   2059e:      	jmp	0x20517 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5d7>
   205a3:      	mov	ecx, 1
   205a8:      	lea	rdi, [rsp + 256]
   205b0:      	xor	edx, edx
   205b2:      	and	edx, 1
   205b5:      	mov	rsi, r14
   205b8:      	mov	r8d, ecx
   205bb:      	call	0x1fe20 <<alloc::raw_vec::RawVecInner>::try_allocate_in>
   205c0:      	mov	rax, qword ptr [rsp + 256]
   205c8:      	test	rax, rax
   205cb:      	jne	0x20ae8 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xba8>
   205d1:      	mov	rax, qword ptr [rsp + 264]
   205d9:      	mov	rdi, qword ptr [rsp + 272]
   205e1:      	mov	qword ptr [rsp], rdi
   205e5:      	cmp	r14, 16
   205e9:      	ja	0x20590 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x650>
   205eb:      	cmp	r14, 8
   205ef:      	jae	0x20578 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x638>
   205f1:      	cmp	r14, 4
   205f5:      	jae	0x20565 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x625>
   205fb:      	test	r14, r14
   205fe:      	je	0x20605 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6c5>
   20600:      	jmp	0x204f6 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5b6>
   20605:      	mov	rbx, rax
   20608:      	jmp	0x20517 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5d7>
   2060d:      	mov	rcx, qword ptr [rsp + 312]
   20615:      	movabs	rbx, -9223372036854775808
   2061f:      	mov	qword ptr [rsp], rcx
   20623:      	jmp	0x2051c <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5dc>
   20628:      	movabs	r8, -9223372036854775807
   20632:      	cmp	rbx, r8
   20635:      	jne	0x2063c <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x6fc>
   20637:      	jmp	0x20534 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5f4>
   2063c:      	mov	rdi, qword ptr [rsp + 240]
   20644:      	xor	eax, eax
   20646:      	mov	esi, 1
   2064b:      	nop	dword ptr [rax + rax]
   20650:      	mov	r9, qword ptr [rdi + 40]
   20654:      	mov	r10, qword ptr [rdi + 24]
   20658:      	mov	r15, qword ptr [rdi + 32]
   2065c:      	cmp	r9, r15
   2065f:      	jb	0x2077b <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x83b>
   20665:      	mov	r10, rax
   20668:      	mov	r15, rax
   2066b:      	nop	dword ptr [rax + rax]
   20670:      	cmp	r10, 1
   20674:      	je	0x20788 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x848>
   2067a:      	nop	word ptr [rax + rax]
   20680:      	test	r10d, r10d
   20683:      	je	0x207c7 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x887>
   20689:      	cmp	r15d, 58
   2068d:      	je	0x207b2 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x872>
   20693:      	lea	rsi, [rsp + 352]
   2069b:      	mov	qword ptr [rsp + 352], 6
   206a7:      	movdqu	xmm0, xmmword ptr [rsp + 56]
   206ad:      	movdqu	xmmword ptr [rsp + 360], xmm0
   206b6:      	call	0x1b890 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   206bb:      	mov	qword ptr [rsp + 72], rax
   206c0:      	mov	qword ptr [rsp + 16], rbx
   206c5:      	mov	rbx, rdx
   206c8:      	mov	r15, rdi
   206cb:      	mov	r12, qword ptr [rsp]
   206cf:      	nop
   206d0:      	mov	rax, qword ptr [rsp + 72]
   206d5:      	test	rax, rax
   206d8:      	jne	0x20808 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8c8>
   206de:      	lea	rdi, [rsp + 520]
   206e6:      	mov	rsi, r15
   206e9:      	call	0x1ad80 <<&mut serde_json::de::Deserializer<serde_json::read::StrRead> as serde_core::de::Deserializer>::deserialize_any::<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor>>
   206ee:      	movdqu	xmm0, xmmword ptr [rsp + 520]
   206f7:      	movdqu	xmmword ptr [rsp + 104], xmm0
   206fd:      	movdqu	xmm0, xmmword ptr [rsp + 536]
   20706:      	movdqu	xmmword ptr [rsp + 120], xmm0
   2070c:      	nop	dword ptr [rax]
   20710:      	mov	rax, qword ptr [rsp + 104]
   20715:      	mov	rcx, qword ptr [rsp + 112]
   2071a:      	mov	rdx, qword ptr [rsp + 120]
   2071f:      	mov	rsi, qword ptr [rsp + 128]
   20727:      	mov	edi, eax
   20729:      	and	edi, 255
   2072f:      	cmp	edi, 6
   20732:      	je	0x20817 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x8d7>
   20738:      	mov	qword ptr [rsp + 144], r12
   20740:      	mov	qword ptr [rsp + 152], rbx
   20748:      	mov	qword ptr [rsp + 160], rax
   20750:      	mov	qword ptr [rsp + 168], rcx
   20758:      	mov	qword ptr [rsp + 176], rdx
   20760:      	mov	qword ptr [rsp + 184], rsi
   20768:      	mov	qword ptr [rsp], rbx
   2076c:      	mov	qword ptr [rsp + 8], r12
   20771:      	mov	rax, qword ptr [rsp + 16]
   20776:      	jmp	0x202d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   2077b:      	movzx	r15d, byte ptr [r10 + r9]
   20780:      	mov	r10, rsi
   20783:      	jmp	0x20670 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x730>
   20788:      	lea	rcx, [r15 - 9]
   2078c:      	cmp	rcx, 64
   20790:      	jae	0x20680 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x740>
   20796:      	mov	r12d, 8388627
   2079c:      	bt	r12, rcx
   207a0:      	jae	0x20680 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x740>
   207a6:      	inc	r9
   207a9:      	mov	qword ptr [rdi + 40], r9
   207ad:      	jmp	0x20650 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x710>
   207b2:      	inc	r9
   207b5:      	mov	qword ptr [rdi + 40], r9
   207b9:      	mov	qword ptr [rsp + 72], 0
   207c2:      	jmp	0x206c0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x780>
   207c7:      	mov	r12, qword ptr [rsp]
   207cb:      	lea	rsi, [rsp + 328]
   207d3:      	mov	qword ptr [rsp + 328], 3
   207df:      	movdqu	xmm0, xmmword ptr [rsp + 56]
   207e5:      	movdqu	xmmword ptr [rsp + 336], xmm0
   207ee:      	call	0x1b890 <<serde_json::de::Deserializer<serde_json::read::StrRead>>::peek_error>
   207f3:      	mov	qword ptr [rsp + 72], rax
   207f8:      	mov	qword ptr [rsp + 16], rbx
   207fd:      	mov	rbx, rdx
   20800:      	mov	r15, rdi
   20803:      	jmp	0x206d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x790>
   20808:      	mov	qword ptr [rsp + 112], rax
   2080d:      	mov	byte ptr [rsp + 104], 6
   20812:      	jmp	0x20710 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x7d0>
   20817:      	mov	qword ptr [rsp + 144], rcx
   2081f:      	movabs	rax, -9223372036854775807
   20829:      	mov	rsi, qword ptr [rsp + 16]
   2082e:      	test	rsi, rsi
   20831:      	jne	0x2084e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x90e>
   20833:      	nop	word ptr [rax + rax]
   2083c:      	nop	dword ptr [rax]
   20840:      	mov	qword ptr [rsp], rbx
   20844:      	mov	qword ptr [rsp + 8], r12
   20849:      	jmp	0x202d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   2084e:      	mov	edx, 1
   20853:      	test	edx, edx
   20855:      	jne	0x20859 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x919>
   20857:      	jmp	0x20840 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x900>
   20859:      	mov	rdi, r12
   2085c:      	call	0x21dc0 <__rustc::__rust_dealloc>
   20861:      	mov	qword ptr [rsp], rbx
   20865:      	mov	qword ptr [rsp + 8], r12
   2086a:      	movabs	rax, -9223372036854775807
   20874:      	jmp	0x202d0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x390>
   20879:      	mov	rax, qword ptr [rsp + 200]
   20881:      	mov	rdx, qword ptr [rsp]
   20885:      	mov	rcx, qword ptr [rsp + 8]
   2088a:      	mov	rbx, qword ptr [rsp + 16]
   2088f:      	jmp	0x2053b <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x5fb>
   20894:      	cmp	rax, 64
   20898:      	jae	0x208aa <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x96a>
   2089a:      	mov	ecx, 7
   2089f:      	bt	rcx, rax
   208a3:      	jae	0x208aa <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x96a>
   208a5:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   208aa:      	cmp	rax, 3
   208ae:      	je	0x209fa <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xaba>
   208b4:      	cmp	rax, 4
   208b8:      	jne	0x208d9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x999>
   208ba:      	lea	rdi, [rbx + 8]
   208be:      	call	0x21a80 <<alloc::vec::Vec<serde_json::value::Value> as core::ops::drop::Drop>::drop>
   208c3:      	mov	rsi, qword ptr [rsp + 720]
   208cb:      	test	rsi, rsi
   208ce:      	jne	0x209cc <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa8c>
   208d4:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   208d9:      	mov	rax, qword ptr [rsp + 720]
   208e1:      	mov	rcx, qword ptr [rsp + 728]
   208e9:      	mov	rdx, qword ptr [rsp + 736]
   208f1:      	test	rax, rax
   208f4:      	jne	0x20972 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa32>
   208f6:      	mov	rax, qword ptr [rsp + 48]
   208fb:      	mov	rcx, qword ptr [rsp + 56]
   20900:      	mov	rdx, qword ptr [rsp + 64]
   20905:      	mov	qword ptr [rsp + 808], 0
   20911:      	mov	qword ptr [rsp + 816], rax
   20919:      	mov	qword ptr [rsp + 824], rcx
   20921:      	mov	qword ptr [rsp + 832], rdx
   20929:      	mov	qword ptr [rsp + 840], 0
   20935:      	mov	qword ptr [rsp + 848], rax
   2093d:      	mov	qword ptr [rsp + 856], rcx
   20945:      	mov	qword ptr [rsp + 864], rdx
   2094d:      	mov	qword ptr [rsp + 872], 0
   20959:      	nop	dword ptr [rax]
   20960:      	lea	rdi, [rsp + 808]
   20968:      	call	0x20fc0 <<alloc::collections::btree::map::IntoIter<alloc::string::String, serde_json::value::Value> as core::ops::drop::Drop>::drop>
   2096d:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20972:      	mov	qword ptr [rsp + 808], 1
   2097e:      	mov	qword ptr [rsp + 816], 0
   2098a:      	mov	qword ptr [rsp + 824], rax
   20992:      	mov	qword ptr [rsp + 832], rcx
   2099a:      	mov	qword ptr [rsp + 840], 1
   209a6:      	mov	qword ptr [rsp + 848], 0
   209b2:      	mov	qword ptr [rsp + 856], rax
   209ba:      	mov	qword ptr [rsp + 864], rcx
   209c2:      	mov	qword ptr [rsp + 872], rdx
   209ca:      	jmp	0x20960 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xa20>
   209cc:      	shl	rsi, 5
   209d0:      	mov	edx, 8
   209d5:      	mov	rdi, qword ptr [rsp + 728]
   209dd:      	test	edx, edx
   209df:      	jne	0x209e6 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xaa6>
   209e1:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209e6:      	test	rsi, rsi
   209e9:      	jne	0x209f0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xab0>
   209eb:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209f0:      	call	0x21dc0 <__rustc::__rust_dealloc>
   209f5:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   209fa:      	mov	rsi, qword ptr [rsp + 720]
   20a02:      	test	rsi, rsi
   20a05:      	jne	0x20a0c <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xacc>
   20a07:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20a0c:      	mov	edx, 1
   20a11:      	mov	rdi, qword ptr [rsp + 728]
   20a19:      	test	edx, edx
   20a1b:      	jne	0x209f0 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xab0>
   20a1d:      	jmp	0x20290 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x350>
   20a22:      	mov	rax, qword ptr [rsp + 512]
   20a2a:      	mov	ecx, dword ptr [rsp + 41]
   20a2e:      	movzx	edx, word ptr [rsp + 45]
   20a33:      	movzx	esi, byte ptr [rsp + 47]
   20a38:      	mov	byte ptr [rsp + 776], 5
   20a40:      	mov	dword ptr [rsp + 777], ecx
   20a47:      	mov	word ptr [rsp + 781], dx
   20a4f:      	mov	byte ptr [rsp + 783], sil
   20a57:      	movdqu	xmm0, xmmword ptr [rsp + 496]
   20a60:      	movdqu	xmmword ptr [rsp + 784], xmm0
   20a69:      	mov	qword ptr [rsp + 800], rax
   20a71:      	jmp	0x1fff9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20a76:      	mov	qword ptr [rsp + 784], rcx
   20a7e:      	mov	byte ptr [rsp + 776], 6
   20a86:      	mov	rdi, rbp
   20a89:      	call	0x20f20 <<alloc::collections::btree::map::BTreeMap<alloc::string::String, serde_json::value::Value> as core::ops::drop::Drop>::drop>
   20a8e:      	jmp	0x1fff9 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb9>
   20a93:      	lea	rbp, [rsp + 496]
   20a9b:      	mov	qword ptr [rsp + 784], r9
   20aa3:      	mov	byte ptr [rsp + 776], 6
   20aab:      	test	r14, r14
   20aae:      	je	0x20a86 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb46>
   20ab0:      	mov	edx, 1
   20ab5:      	test	edx, edx
   20ab7:      	je	0x20a86 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb46>
   20ab9:      	mov	rdi, r15
   20abc:      	mov	rsi, r14
   20abf:      	call	0x21dc0 <__rustc::__rust_dealloc>
   20ac4:      	jmp	0x20a86 <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0xb46>
   20ac6:      	mov	r15, qword ptr [rsp + 232]
   20ace:      	jmp	0x2007e <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x13e>
   20ad3:      	mov	rdi, qword ptr [rsp + 288]
   20adb:      	mov	rsi, qword ptr [rsp + 296]
   20ae3:      	call	0x6040b <alloc::raw_vec::handle_error::hfa86a3a4628bd209>
   20ae8:      	mov	rdi, qword ptr [rsp + 264]
   20af0:      	mov	rsi, qword ptr [rsp + 272]
   20af8:      	call	0x6040b <alloc::raw_vec::handle_error::hfa86a3a4628bd209>
   20afd:      	mov	rdi, r15
   20b00:      	mov	rdx, qword ptr [rsp]
   20b04:      	mov	r12, qword ptr [rsp + 8]
   20b09:      	mov	rbx, qword ptr [rsp + 16]
   20b0e:      	jmp	0x207cb <<<serde_json::value::Value as serde_core::de::Deserialize>::deserialize::ValueVisitor as serde_core::de::Visitor>::visit_map::<serde_json::de::MapAccess<serde_json::read::StrRead>>+0x88b>
