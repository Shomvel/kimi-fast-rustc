
/Users/shom/Downloads/kfrc-return-copies-e2b-1210/direct/semver/driver:	file format elf64-x86-64

Disassembly of section .text:

0000000000016c40 <semver::parse::comparator>:
   16c40:      	push	rbx
   16c41:      	push	rbp
   16c42:      	push	r12
   16c44:      	push	r13
   16c46:      	push	r14
   16c48:      	push	r15
   16c4a:      	sub	rsp, 520
   16c51:      	mov	qword ptr [rsp + 32], rdi
   16c56:      	mov	r13, rdx
   16c59:      	xor	ebx, ebx
   16c5b:      	lea	rdi, [rsp + 408]
   16c63:      	mov	rdx, r13
   16c66:      	call	0x18020 <semver::parse::op>
   16c6b:      	movzx	r15d, byte ptr [rsp + 408]
   16c74:      	mov	rdi, qword ptr [rsp + 416]
   16c7c:      	mov	rsi, qword ptr [rsp + 424]
   16c84:      	cmp	r13, rsi
   16c87:      	sete	r13b
   16c8b:      	movzx	r13d, r13b
   16c8f:      	mov	edx, 32
   16c94:      	call	0x19940 <<str>::trim_start_matches::<char>>
   16c99:      	xor	ecx, ecx
   16c9b:      	lea	rdi, [rsp + 384]
   16ca3:      	mov	rsi, rax
   16ca6:      	call	0x17d80 <semver::parse::numeric_identifier>
   16cab:      	mov	rax, qword ptr [rsp + 384]
   16cb3:      	mov	r8, qword ptr [rsp + 392]
   16cbb:      	mov	rdx, qword ptr [rsp + 400]
   16cc3:      	test	r8, r8
   16cc6:      	sete	sil
   16cca:      	movzx	esi, sil
   16cce:      	test	esi, esi
   16cd0:      	cmovne	rdx, rbx
   16cd4:      	test	esi, esi
   16cd6:      	jne	0x17473 <semver::parse::comparator+0x833>
   16cdc:      	mov	qword ptr [rsp + 40], rax
   16ce1:      	lea	rsi, [rsp + 256]
   16ce9:      	mov	dword ptr [rsp + 256], 0
   16cf4:      	mov	byte ptr [rsp + 256], 46
   16cfc:      	cmp	rdx, 1
   16d00:      	jae	0x16e87 <semver::parse::comparator+0x247>
   16d06:      	mov	rsi, rbx
   16d09:      	mov	r9, rbx
   16d0c:      	xor	r10d, r10d
   16d0f:      	test	rsi, rsi
   16d12:      	jne	0x16eb1 <semver::parse::comparator+0x271>
   16d18:      	xor	r12d, r12d
   16d1b:      	xor	edi, edi
   16d1d:      	mov	qword ptr [rsp], r15
   16d21:      	mov	qword ptr [rsp + 8], rdi
   16d26:      	mov	r15, r10
   16d29:      	xor	ecx, ecx
   16d2b:      	lea	rax, [rsp + 248]
   16d33:      	mov	dword ptr [rsp + 248], 0
   16d3e:      	mov	byte ptr [rsp + 248], 46
   16d46:      	cmp	rdx, 1
   16d4a:      	jae	0x17027 <semver::parse::comparator+0x3e7>
   16d50:      	mov	r14, rbx
   16d53:      	mov	rbp, rbx
   16d56:      	test	r14, r14
   16d59:      	jne	0x17044 <semver::parse::comparator+0x404>
   16d5f:      	xor	r14d, r14d
   16d62:      	xor	ebp, ebp
   16d64:      	mov	qword ptr [rsp + 16], rcx
   16d69:      	mov	rdi, r8
   16d6c:      	mov	rcx, rdx
   16d6f:      	mov	r15, qword ptr [rsp]
   16d73:      	cmp	r14, 1
   16d77:      	sete	r13b
   16d7b:      	movzx	r13d, r13b
   16d7f:      	test	r13d, r13d
   16d82:      	je	0x16db3 <semver::parse::comparator+0x173>
   16d84:      	lea	rdx, [rsp + 240]
   16d8c:      	mov	dword ptr [rsp + 240], 0
   16d97:      	mov	byte ptr [rsp + 240], 45
   16d9f:      	cmp	rcx, 1
   16da3:      	jb	0x16db3 <semver::parse::comparator+0x173>
   16da5:      	movzx	edx, byte ptr [rdx]
   16da8:      	movzx	esi, byte ptr [rdi]
   16dab:      	sub	edx, esi
   16dad:      	je	0x171e2 <semver::parse::comparator+0x5a2>
   16db3:      	or	rbx, -1
   16db7:      	mov	r8, qword ptr [rsp + 16]
   16dbc:      	mov	rdx, rcx
   16dbf:      	mov	qword ptr [rsp + 280], rbx
   16dc7:      	test	r13d, r13d
   16dca:      	jne	0x172f5 <semver::parse::comparator+0x6b5>
   16dd0:      	mov	r13, r8
   16dd3:      	mov	rsi, rdx
   16dd6:      	mov	edx, 32
   16ddb:      	call	0x19940 <<str>::trim_start_matches::<char>>
   16de0:      	mov	ecx, dword ptr [rsp + 105]
   16de4:      	movzx	r8d, word ptr [rsp + 109]
   16dea:      	movzx	edi, byte ptr [rsp + 111]
   16def:      	lea	rsi, [rsp + 112]
   16df4:      	mov	qword ptr [rsp + 112], r12
   16df9:      	mov	r9, qword ptr [rsp + 8]
   16dfe:      	mov	qword ptr [rsp + 120], r9
   16e03:      	mov	qword ptr [rsp + 128], r14
   16e0b:      	mov	qword ptr [rsp + 136], rbp
   16e13:      	mov	qword ptr [rsp + 144], rbx
   16e1b:      	mov	r9, qword ptr [rsp + 40]
   16e20:      	mov	qword ptr [rsp + 152], r9
   16e28:      	mov	byte ptr [rsp + 160], r15b
   16e30:      	mov	dword ptr [rsp + 161], ecx
   16e37:      	mov	word ptr [rsp + 165], r8w
   16e40:      	mov	byte ptr [rsp + 167], dil
   16e48:      	mov	byte ptr [rsp + 168], r13b
   16e50:      	mov	qword ptr [rsp + 176], rax
   16e58:      	mov	qword ptr [rsp + 184], rdx
   16e60:      	mov	edx, 80
   16e65:      	mov	r12, qword ptr [rsp + 32]
   16e6a:      	mov	rdi, r12
   16e6d:      	call	0x582b0 <memcpy@plt>
   16e72:      	mov	rax, r12
   16e75:      	add	rsp, 520
   16e7c:      	pop	r15
   16e7e:      	pop	r14
   16e80:      	pop	r13
   16e82:      	pop	r12
   16e84:      	pop	rbp
   16e85:      	pop	rbx
   16e86:      	ret
   16e87:      	movzx	esi, byte ptr [rsi]
   16e8a:      	movzx	edi, byte ptr [r8]
   16e8e:      	sub	esi, edi
   16e90:      	sete	dil
   16e94:      	movzx	edi, dil
   16e98:      	lea	r9, [rdx - 1]
   16e9c:      	lea	rsi, [r8 + 1]
   16ea0:      	test	edi, edi
   16ea2:      	cmove	rsi, rbx
   16ea6:      	test	edi, edi
   16ea8:      	cmove	r9, rbx
   16eac:      	jmp	0x16d0c <semver::parse::comparator+0xcc>
   16eb1:      	lea	rdx, [rsp + 224]
   16eb9:      	mov	dword ptr [rsp + 224], 0
   16ec4:      	mov	byte ptr [rsp + 224], 42
   16ecc:      	cmp	r9, 1
   16ed0:      	setae	dil
   16ed4:      	movzx	edi, dil
   16ed8:      	test	edi, edi
   16eda:      	je	0x16f2b <semver::parse::comparator+0x2eb>
   16edc:      	movzx	edx, byte ptr [rdx]
   16edf:      	movzx	ecx, byte ptr [rsi]
   16ee2:      	sub	edx, ecx
   16ee4:      	sete	cl
   16ee7:      	movzx	ecx, cl
   16eea:      	lea	rdx, [r9 - 1]
   16eee:      	lea	r8, [rsi + 1]
   16ef2:      	test	ecx, ecx
   16ef4:      	cmove	r8, rbx
   16ef8:      	test	ecx, ecx
   16efa:      	cmove	rdx, rbx
   16efe:      	test	r8, r8
   16f01:      	je	0x16f2b <semver::parse::comparator+0x2eb>
   16f03:      	test	r13d, r13d
   16f06:      	jne	0x16fbe <semver::parse::comparator+0x37e>
   16f0c:      	xor	r12d, r12d
   16f0f:      	xor	edi, edi
   16f11:      	mov	r10d, 1
   16f17:      	mov	qword ptr [rsp], r15
   16f1b:      	mov	qword ptr [rsp + 8], rdi
   16f20:      	mov	r15d, r10d
   16f23:      	mov	ecx, r10d
   16f26:      	jmp	0x16d2b <semver::parse::comparator+0xeb>
   16f2b:      	lea	rcx, [rsp + 216]
   16f33:      	mov	dword ptr [rsp + 216], 0
   16f3e:      	mov	byte ptr [rsp + 216], 120
   16f46:      	test	edi, edi
   16f48:      	je	0x16f73 <semver::parse::comparator+0x333>
   16f4a:      	movzx	ecx, byte ptr [rcx]
   16f4d:      	movzx	edx, byte ptr [rsi]
   16f50:      	sub	ecx, edx
   16f52:      	sete	cl
   16f55:      	movzx	ecx, cl
   16f58:      	lea	rdx, [r9 - 1]
   16f5c:      	lea	r8, [rsi + 1]
   16f60:      	test	ecx, ecx
   16f62:      	cmove	r8, rbx
   16f66:      	test	ecx, ecx
   16f68:      	cmove	rdx, rbx
   16f6c:      	test	r8, r8
   16f6f:      	je	0x16f73 <semver::parse::comparator+0x333>
   16f71:      	jmp	0x16f03 <semver::parse::comparator+0x2c3>
   16f73:      	lea	rcx, [rsp + 208]
   16f7b:      	mov	dword ptr [rsp + 208], 0
   16f86:      	mov	byte ptr [rsp + 208], 88
   16f8e:      	test	edi, edi
   16f90:      	je	0x16fc9 <semver::parse::comparator+0x389>
   16f92:      	movzx	ecx, byte ptr [rcx]
   16f95:      	movzx	edx, byte ptr [rsi]
   16f98:      	sub	ecx, edx
   16f9a:      	sete	cl
   16f9d:      	movzx	ecx, cl
   16fa0:      	lea	rdx, [r9 - 1]
   16fa4:      	lea	r8, [rsi + 1]
   16fa8:      	test	ecx, ecx
   16faa:      	cmove	r8, rbx
   16fae:      	test	ecx, ecx
   16fb0:      	cmove	rdx, rbx
   16fb4:      	test	r8, r8
   16fb7:      	je	0x16fc9 <semver::parse::comparator+0x389>
   16fb9:      	jmp	0x16f03 <semver::parse::comparator+0x2c3>
   16fbe:      	mov	r15d, 7
   16fc4:      	jmp	0x16f0c <semver::parse::comparator+0x2cc>
   16fc9:      	lea	rdi, [rsp + 360]
   16fd1:      	mov	rdx, r9
   16fd4:      	mov	ecx, 1
   16fd9:      	call	0x17d80 <semver::parse::numeric_identifier>
   16fde:      	mov	rdi, qword ptr [rsp + 360]
   16fe6:      	mov	r8, qword ptr [rsp + 368]
   16fee:      	mov	rdx, qword ptr [rsp + 376]
   16ff6:      	test	r8, r8
   16ff9:      	sete	al
   16ffc:      	movzx	eax, al
   16fff:      	test	eax, eax
   17001:      	cmovne	rdx, rbx
   17005:      	test	eax, eax
   17007:      	jne	0x17466 <semver::parse::comparator+0x826>
   1700d:      	mov	r12d, 1
   17013:      	mov	qword ptr [rsp], r15
   17017:      	mov	qword ptr [rsp + 8], rdi
   1701c:      	xor	r15d, r15d
   1701f:      	mov	ecx, r12d
   17022:      	jmp	0x16d2b <semver::parse::comparator+0xeb>
   17027:      	movzx	eax, byte ptr [rax]
   1702a:      	movzx	esi, byte ptr [r8]
   1702e:      	sub	eax, esi
   17030:      	je	0x17037 <semver::parse::comparator+0x3f7>
   17032:      	jmp	0x16d50 <semver::parse::comparator+0x110>
   17037:      	lea	rbp, [rdx - 1]
   1703b:      	lea	r14, [r8 + 1]
   1703f:      	jmp	0x16d56 <semver::parse::comparator+0x116>
   17044:      	lea	rdx, [rsp + 200]
   1704c:      	mov	dword ptr [rsp + 200], 0
   17057:      	mov	byte ptr [rsp + 200], 42
   1705f:      	cmp	rbp, 1
   17063:      	jb	0x170b4 <semver::parse::comparator+0x474>
   17065:      	movzx	edx, byte ptr [rdx]
   17068:      	movzx	esi, byte ptr [r14]
   1706c:      	sub	edx, esi
   1706e:      	sete	sil
   17072:      	movzx	esi, sil
   17076:      	lea	rdx, [rbp - 1]
   1707a:      	lea	rdi, [r14 + 1]
   1707e:      	test	esi, esi
   17080:      	cmove	rdi, rbx
   17084:      	test	esi, esi
   17086:      	cmove	rdx, rbx
   1708a:      	test	rdi, rdi
   1708d:      	je	0x170b4 <semver::parse::comparator+0x474>
   1708f:      	test	r13d, r13d
   17092:      	mov	r15d, 7
   17098:      	jne	0x1709e <semver::parse::comparator+0x45e>
   1709a:      	mov	r15, qword ptr [rsp]
   1709e:      	xor	r14d, r14d
   170a1:      	xor	ebp, ebp
   170a3:      	mov	qword ptr [rsp + 16], 2
   170ac:      	mov	rcx, rdx
   170af:      	jmp	0x16d73 <semver::parse::comparator+0x133>
   170b4:      	lea	rsi, [rsp + 192]
   170bc:      	mov	dword ptr [rsp + 192], 0
   170c7:      	mov	edx, 4
   170cc:      	mov	edi, 120
   170d1:      	call	0x16b30 <core::char::methods::encode_utf8_raw::hdb97e547fb6a957b>
   170d6:      	mov	rbx, rdx
   170d9:      	cmp	rbp, rbx
   170dc:      	jae	0x170eb <semver::parse::comparator+0x4ab>
   170de:      	xor	ebx, ebx
   170e0:      	xor	edx, edx
   170e2:      	xor	edi, edi
   170e4:      	test	rdi, rdi
   170e7:      	je	0x17161 <semver::parse::comparator+0x521>
   170e9:      	jmp	0x1708f <semver::parse::comparator+0x44f>
   170eb:      	cmp	rbx, 1
   170ef:      	je	0x17156 <semver::parse::comparator+0x516>
   170f1:      	xor	edx, edx
   170f3:      	test	rbx, rbx
   170f6:      	jne	0x1711d <semver::parse::comparator+0x4dd>
   170f8:      	test	edx, edx
   170fa:      	sete	al
   170fd:      	movzx	eax, al
   17100:      	mov	rdx, rbp
   17103:      	sub	rdx, rbx
   17106:      	lea	rdi, [r14 + rbx]
   1710a:      	test	eax, eax
   1710c:      	mov	ebx, 0
   17111:      	cmove	rdi, rbx
   17115:      	test	eax, eax
   17117:      	cmove	rdx, rbx
   1711b:      	jmp	0x170e4 <semver::parse::comparator+0x4a4>
   1711d:      	movzx	edx, byte ptr [rax]
   17120:      	movzx	esi, byte ptr [r14]
   17124:      	sub	edx, esi
   17126:      	setne	sil
   1712a:      	movzx	esi, sil
   1712e:      	cmp	rbx, 1
   17132:      	sete	dil
   17136:      	movzx	edi, dil
   1713a:      	or	esi, edi
   1713c:      	je	0x17140 <semver::parse::comparator+0x500>
   1713e:      	jmp	0x170f8 <semver::parse::comparator+0x4b8>
   17140:      	mov	rdi, rax
   17143:      	mov	rsi, r14
   17146:      	mov	rdx, rbx
   17149:      	call	0x582c0 <memcmp@plt>
   1714e:      	movsxd	rax, eax
   17151:      	mov	rdx, rax
   17154:      	jmp	0x170f8 <semver::parse::comparator+0x4b8>
   17156:      	movzx	edx, byte ptr [rax]
   17159:      	movzx	ecx, byte ptr [r14]
   1715d:      	sub	edx, ecx
   1715f:      	jmp	0x170f8 <semver::parse::comparator+0x4b8>
   17161:      	mov	edi, 88
   17166:      	mov	rsi, r14
   17169:      	mov	rdx, rbp
   1716c:      	call	0x19af0 <_$LT$char$u20$as$u20$core..str..pattern..Pattern$GT$::strip_prefix_of::hb72a379e1224f314>
   17171:      	mov	rdi, rax
   17174:      	test	rdi, rdi
   17177:      	je	0x1717e <semver::parse::comparator+0x53e>
   17179:      	jmp	0x1708f <semver::parse::comparator+0x44f>
   1717e:      	test	r15d, r15d
   17181:      	jne	0x17449 <semver::parse::comparator+0x809>
   17187:      	lea	rdi, [rsp + 336]
   1718f:      	mov	rsi, r14
   17192:      	mov	rdx, rbp
   17195:      	mov	r13d, 2
   1719b:      	mov	ecx, r13d
   1719e:      	call	0x17d80 <semver::parse::numeric_identifier>
   171a3:      	mov	rbp, qword ptr [rsp + 336]
   171ab:      	mov	rdi, qword ptr [rsp + 344]
   171b3:      	mov	rcx, qword ptr [rsp + 352]
   171bb:      	test	rdi, rdi
   171be:      	sete	dl
   171c1:      	movzx	edx, dl
   171c4:      	test	edx, edx
   171c6:      	cmovne	rcx, rbx
   171ca:      	test	edx, edx
   171cc:      	jne	0x1743c <semver::parse::comparator+0x7fc>
   171d2:      	mov	r14d, 1
   171d8:      	mov	qword ptr [rsp + 16], r13
   171dd:      	jmp	0x16d6f <semver::parse::comparator+0x12f>
   171e2:      	cmp	rcx, 1
   171e6:      	jbe	0x171fb <semver::parse::comparator+0x5bb>
   171e8:      	movzx	edx, byte ptr [rdi + 1]
   171ec:      	movsx	rdx, dl
   171f0:      	cmp	rdx, -64
   171f4:      	jge	0x17205 <semver::parse::comparator+0x5c5>
   171f6:      	jmp	0x17483 <semver::parse::comparator+0x843>
   171fb:      	cmp	rcx, 1
   171ff:      	jne	0x17483 <semver::parse::comparator+0x843>
   17205:      	lea	rdx, [rcx - 1]
   17209:      	lea	rsi, [rdi + 1]
   1720d:      	lea	rdi, [rsp + 312]
   17215:      	call	0x17f90 <semver::parse::prerelease_identifier>
   1721a:      	mov	rax, qword ptr [rsp + 312]
   17222:      	mov	rcx, qword ptr [rsp + 320]
   1722a:      	mov	rdx, qword ptr [rsp + 328]
   17232:      	test	rax, rax
   17235:      	sete	sil
   17239:      	movzx	esi, sil
   1723d:      	test	esi, esi
   1723f:      	cmovne	rdx, rbx
   17243:      	test	esi, esi
   17245:      	jne	0x172dc <semver::parse::comparator+0x69c>
   1724b:      	mov	qword ptr [rsp + 16], rax
   17250:      	mov	qword ptr [rsp + 24], rdx
   17255:      	lea	rdi, [rsp + 272]
   1725d:      	mov	qword ptr [rsp + 272], rax
   17265:      	mov	rbx, rcx
   17268:      	call	0x18c18 <<semver::identifier::Identifier>::is_empty>
   1726d:      	and	eax, 1
   17270:      	mov	r8d, 3
   17276:      	test	eax, eax
   17278:      	jne	0x1728c <semver::parse::comparator+0x64c>
   1727a:      	mov	rdi, rbx
   1727d:      	mov	rbx, qword ptr [rsp + 16]
   17282:      	mov	rdx, qword ptr [rsp + 24]
   17287:      	jmp	0x16dbf <semver::parse::comparator+0x17f>
   1728c:      	mov	byte ptr [rsp + 185], 3
   17294:      	mov	byte ptr [rsp + 184], 7
   1729c:      	mov	rax, qword ptr [rsp + 184]
   172a4:      	mov	qword ptr [rsp + 440], rax
   172ac:      	mov	qword ptr [rsp + 432], 2
   172b8:      	lea	rdi, [rsp + 272]
   172c0:      	call	0x18d00 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   172c5:      	mov	r12, qword ptr [rsp + 32]
   172ca:      	lea	rsi, [rsp + 432]
   172d2:      	mov	edx, 80
   172d7:      	jmp	0x16e6a <semver::parse::comparator+0x22a>
   172dc:      	mov	rbx, rcx
   172df:      	mov	qword ptr [rsp + 440], rbx
   172e7:      	mov	qword ptr [rsp + 432], 2
   172f3:      	jmp	0x172c5 <semver::parse::comparator+0x685>
   172f5:      	lea	rsi, [rsp + 232]
   172fd:      	mov	dword ptr [rsp + 232], 0
   17308:      	mov	byte ptr [rsp + 232], 43
   17310:      	cmp	rdx, 1
   17314:      	jae	0x1731e <semver::parse::comparator+0x6de>
   17316:      	mov	r13, r8
   17319:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   1731e:      	movzx	esi, byte ptr [rsi]
   17321:      	movzx	r9d, byte ptr [rdi]
   17325:      	sub	esi, r9d
   17328:      	je	0x17332 <semver::parse::comparator+0x6f2>
   1732a:      	mov	r13, r8
   1732d:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   17332:      	cmp	rdx, 1
   17336:      	jbe	0x1734e <semver::parse::comparator+0x70e>
   17338:      	movzx	esi, byte ptr [rdi + 1]
   1733c:      	movsx	rsi, sil
   17340:      	cmp	rsi, -64
   17344:      	jge	0x17358 <semver::parse::comparator+0x718>
   17346:      	mov	rsi, rdx
   17349:      	jmp	0x17499 <semver::parse::comparator+0x859>
   1734e:      	cmp	rdx, 1
   17352:      	jne	0x174ad <semver::parse::comparator+0x86d>
   17358:      	dec	rdx
   1735b:      	lea	rsi, [rdi + 1]
   1735f:      	lea	rdi, [rsp + 288]
   17367:      	call	0x17cc0 <semver::parse::build_identifier>
   1736c:      	mov	rax, qword ptr [rsp + 288]
   17374:      	mov	r13, qword ptr [rsp + 296]
   1737c:      	mov	rdx, qword ptr [rsp + 304]
   17384:      	test	rax, rax
   17387:      	sete	sil
   1738b:      	movzx	esi, sil
   1738f:      	test	rsi, rsi
   17392:      	mov	edi, 0
   17397:      	cmovne	rdx, rdi
   1739b:      	test	esi, esi
   1739d:      	jne	0x17426 <semver::parse::comparator+0x7e6>
   173a3:      	mov	qword ptr [rsp], rdx
   173a7:      	lea	rdi, [rsp + 264]
   173af:      	mov	qword ptr [rsp + 264], rax
   173b7:      	call	0x18c18 <<semver::identifier::Identifier>::is_empty>
   173bc:      	and	eax, 1
   173bf:      	jne	0x173e0 <semver::parse::comparator+0x7a0>
   173c1:      	lea	rdi, [rsp + 264]
   173c9:      	call	0x18d00 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   173ce:      	mov	rdi, r13
   173d1:      	mov	rdx, qword ptr [rsp]
   173d5:      	mov	r13d, 4
   173db:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   173e0:      	lea	rdi, [rsp + 264]
   173e8:      	mov	byte ptr [rsp + 185], 4
   173f0:      	mov	byte ptr [rsp + 184], 7
   173f8:      	mov	rax, qword ptr [rsp + 184]
   17400:      	mov	qword ptr [rsp + 440], rax
   17408:      	mov	qword ptr [rsp + 432], 2
   17414:      	call	0x18d00 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   17419:      	lea	rdi, [rsp + 280]
   17421:      	jmp	0x172c0 <semver::parse::comparator+0x680>
   17426:      	mov	qword ptr [rsp + 440], r13
   1742e:      	mov	qword ptr [rsp + 432], 2
   1743a:      	jmp	0x17419 <semver::parse::comparator+0x7d9>
   1743c:      	mov	qword ptr [rsp + 440], rbp
   17444:      	jmp	0x172e7 <semver::parse::comparator+0x6a7>
   17449:      	mov	byte ptr [rsp + 184], 10
   17451:      	mov	rax, qword ptr [rsp + 184]
   17459:      	mov	qword ptr [rsp + 440], rax
   17461:      	jmp	0x172e7 <semver::parse::comparator+0x6a7>
   17466:      	mov	qword ptr [rsp + 440], rdi
   1746e:      	jmp	0x172e7 <semver::parse::comparator+0x6a7>
   17473:      	mov	r9, rax
   17476:      	mov	qword ptr [rsp + 440], r9
   1747e:      	jmp	0x172e7 <semver::parse::comparator+0x6a7>
   17483:      	lea	r8, [rip + 270310]      # 0x59470 <.Lkfrc_fdc2a7d9b309cc5c__RNvNtCslML9pWtLnxE_6semver5parse10comparator_alloc327>
   1748a:      	mov	rsi, rcx
   1748d:      	push	1
   1748f:      	pop	rdx
   17490:      	call	0x55bc0 <core::str::slice_error_fail::h64494ac06e4010db>
   17495:      	xor	edi, edi
   17497:      	xor	esi, esi
   17499:      	push	1
   1749b:      	pop	rdx
   1749c:      	lea	r8, [rip + 270309]      # 0x59488 <.Lkfrc_fdc2a7d9b309cc5c__RNvNtCslML9pWtLnxE_6semver5parse10comparator_alloc329>
   174a3:      	mov	rcx, rsi
   174a6:      	call	0x55bc0 <core::str::slice_error_fail::h64494ac06e4010db>
   174ab:      	ud2
   174ad:      	mov	rsi, rdx
   174b0:      	jmp	0x17499 <semver::parse::comparator+0x859>
