
/Users/shom/Downloads/kfrc-carry-validation-1210/actual-main/main/semver/driver:	file format elf64-x86-64

Disassembly of section .text:

0000000000016c40 <semver::parse::comparator>:
   16c40:      	push	rbx
   16c41:      	push	rbp
   16c42:      	push	r12
   16c44:      	push	r13
   16c46:      	push	r14
   16c48:      	push	r15
   16c4a:      	sub	rsp, 568
   16c51:      	mov	qword ptr [rsp + 32], rdi
   16c56:      	mov	r13, rdx
   16c59:      	xor	ebx, ebx
   16c5b:      	lea	rdi, [rsp + 456]
   16c63:      	mov	rdx, r13
   16c66:      	call	0x18060 <semver::parse::op>
   16c6b:      	movzx	r15d, byte ptr [rsp + 456]
   16c74:      	mov	rdi, qword ptr [rsp + 464]
   16c7c:      	mov	rsi, qword ptr [rsp + 472]
   16c84:      	cmp	r13, rsi
   16c87:      	sete	r13b
   16c8b:      	movzx	r13d, r13b
   16c8f:      	mov	edx, 32
   16c94:      	call	0x19980 <<str>::trim_start_matches::<char>>
   16c99:      	xor	ecx, ecx
   16c9b:      	lea	rdi, [rsp + 432]
   16ca3:      	mov	rsi, rax
   16ca6:      	call	0x17dc0 <semver::parse::numeric_identifier>
   16cab:      	mov	rax, qword ptr [rsp + 432]
   16cb3:      	mov	r8, qword ptr [rsp + 440]
   16cbb:      	mov	rdx, qword ptr [rsp + 448]
   16cc3:      	test	r8, r8
   16cc6:      	sete	sil
   16cca:      	movzx	esi, sil
   16cce:      	test	esi, esi
   16cd0:      	cmovne	rdx, rbx
   16cd4:      	test	esi, esi
   16cd6:      	jne	0x174a6 <semver::parse::comparator+0x866>
   16cdc:      	mov	qword ptr [rsp + 40], rax
   16ce1:      	lea	rsi, [rsp + 304]
   16ce9:      	mov	dword ptr [rsp + 304], 0
   16cf4:      	mov	byte ptr [rsp + 304], 46
   16cfc:      	cmp	rdx, 1
   16d00:      	jae	0x16ecd <semver::parse::comparator+0x28d>
   16d06:      	mov	rsi, rbx
   16d09:      	mov	r9, rbx
   16d0c:      	xor	r10d, r10d
   16d0f:      	test	rsi, rsi
   16d12:      	jne	0x16ef7 <semver::parse::comparator+0x2b7>
   16d18:      	xor	r12d, r12d
   16d1b:      	xor	edi, edi
   16d1d:      	mov	qword ptr [rsp], r15
   16d21:      	mov	qword ptr [rsp + 8], rdi
   16d26:      	mov	r15, r10
   16d29:      	xor	ecx, ecx
   16d2b:      	lea	rax, [rsp + 296]
   16d33:      	mov	dword ptr [rsp + 296], 0
   16d3e:      	mov	byte ptr [rsp + 296], 46
   16d46:      	cmp	rdx, 1
   16d4a:      	jae	0x1706d <semver::parse::comparator+0x42d>
   16d50:      	mov	r14, rbx
   16d53:      	mov	rbp, rbx
   16d56:      	test	r14, r14
   16d59:      	jne	0x1708a <semver::parse::comparator+0x44a>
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
   16d84:      	lea	rdx, [rsp + 288]
   16d8c:      	mov	dword ptr [rsp + 288], 0
   16d97:      	mov	byte ptr [rsp + 288], 45
   16d9f:      	cmp	rcx, 1
   16da3:      	jb	0x16db3 <semver::parse::comparator+0x173>
   16da5:      	movzx	edx, byte ptr [rdx]
   16da8:      	movzx	esi, byte ptr [rdi]
   16dab:      	sub	edx, esi
   16dad:      	je	0x17228 <semver::parse::comparator+0x5e8>
   16db3:      	or	rbx, -1
   16db7:      	mov	r8, qword ptr [rsp + 16]
   16dbc:      	mov	rdx, rcx
   16dbf:      	mov	qword ptr [rsp + 328], rbx
   16dc7:      	test	r13d, r13d
   16dca:      	jne	0x17328 <semver::parse::comparator+0x6e8>
   16dd0:      	mov	r13, r8
   16dd3:      	mov	rsi, rdx
   16dd6:      	mov	edx, 32
   16ddb:      	call	0x19980 <<str>::trim_start_matches::<char>>
   16de0:      	mov	ecx, dword ptr [rsp + 153]
   16de7:      	movzx	esi, word ptr [rsp + 157]
   16def:      	movzx	edi, byte ptr [rsp + 159]
   16df7:      	mov	qword ptr [rsp + 48], r12
   16dfc:      	mov	r8, qword ptr [rsp + 8]
   16e01:      	mov	qword ptr [rsp + 56], r8
   16e06:      	mov	qword ptr [rsp + 64], r14
   16e0b:      	mov	qword ptr [rsp + 72], rbp
   16e10:      	mov	qword ptr [rsp + 80], rbx
   16e15:      	mov	r8, qword ptr [rsp + 40]
   16e1a:      	mov	qword ptr [rsp + 88], r8
   16e1f:      	mov	byte ptr [rsp + 96], r15b
   16e24:      	mov	dword ptr [rsp + 97], ecx
   16e28:      	mov	word ptr [rsp + 101], si
   16e2d:      	mov	byte ptr [rsp + 103], dil
   16e32:      	lea	rsi, [rsp + 160]
   16e3a:      	movdqu	xmm0, xmmword ptr [rsp + 48]
   16e40:      	movdqu	xmmword ptr [rsp + 160], xmm0
   16e49:      	movdqu	xmm0, xmmword ptr [rsp + 64]
   16e4f:      	movdqu	xmmword ptr [rsp + 176], xmm0
   16e58:      	movdqu	xmm0, xmmword ptr [rsp + 80]
   16e5e:      	movdqu	xmmword ptr [rsp + 192], xmm0
   16e67:      	mov	rcx, qword ptr [rsp + 96]
   16e6c:      	mov	qword ptr [rsp + 208], rcx
   16e74:      	mov	byte ptr [rsp + 216], r13b
   16e7c:      	mov	qword ptr [rsp + 224], rax
   16e84:      	mov	qword ptr [rsp + 232], rdx
   16e8c:      	lea	rdi, [rsp + 480]
   16e94:      	mov	edx, 80
   16e99:      	call	0x582f0 <memcpy@plt>
   16e9e:      	lea	rsi, [rsp + 480]
   16ea6:      	mov	edx, 80
   16eab:      	mov	r12, qword ptr [rsp + 32]
   16eb0:      	mov	rdi, r12
   16eb3:      	call	0x582f0 <memcpy@plt>
   16eb8:      	mov	rax, r12
   16ebb:      	add	rsp, 568
   16ec2:      	pop	r15
   16ec4:      	pop	r14
   16ec6:      	pop	r13
   16ec8:      	pop	r12
   16eca:      	pop	rbp
   16ecb:      	pop	rbx
   16ecc:      	ret
   16ecd:      	movzx	esi, byte ptr [rsi]
   16ed0:      	movzx	edi, byte ptr [r8]
   16ed4:      	sub	esi, edi
   16ed6:      	sete	dil
   16eda:      	movzx	edi, dil
   16ede:      	lea	r9, [rdx - 1]
   16ee2:      	lea	rsi, [r8 + 1]
   16ee6:      	test	edi, edi
   16ee8:      	cmove	rsi, rbx
   16eec:      	test	edi, edi
   16eee:      	cmove	r9, rbx
   16ef2:      	jmp	0x16d0c <semver::parse::comparator+0xcc>
   16ef7:      	lea	rdx, [rsp + 272]
   16eff:      	mov	dword ptr [rsp + 272], 0
   16f0a:      	mov	byte ptr [rsp + 272], 42
   16f12:      	cmp	r9, 1
   16f16:      	setae	dil
   16f1a:      	movzx	edi, dil
   16f1e:      	test	edi, edi
   16f20:      	je	0x16f71 <semver::parse::comparator+0x331>
   16f22:      	movzx	edx, byte ptr [rdx]
   16f25:      	movzx	ecx, byte ptr [rsi]
   16f28:      	sub	edx, ecx
   16f2a:      	sete	cl
   16f2d:      	movzx	ecx, cl
   16f30:      	lea	rdx, [r9 - 1]
   16f34:      	lea	r8, [rsi + 1]
   16f38:      	test	ecx, ecx
   16f3a:      	cmove	r8, rbx
   16f3e:      	test	ecx, ecx
   16f40:      	cmove	rdx, rbx
   16f44:      	test	r8, r8
   16f47:      	je	0x16f71 <semver::parse::comparator+0x331>
   16f49:      	test	r13d, r13d
   16f4c:      	jne	0x17004 <semver::parse::comparator+0x3c4>
   16f52:      	xor	r12d, r12d
   16f55:      	xor	edi, edi
   16f57:      	mov	r10d, 1
   16f5d:      	mov	qword ptr [rsp], r15
   16f61:      	mov	qword ptr [rsp + 8], rdi
   16f66:      	mov	r15d, r10d
   16f69:      	mov	ecx, r10d
   16f6c:      	jmp	0x16d2b <semver::parse::comparator+0xeb>
   16f71:      	lea	rcx, [rsp + 264]
   16f79:      	mov	dword ptr [rsp + 264], 0
   16f84:      	mov	byte ptr [rsp + 264], 120
   16f8c:      	test	edi, edi
   16f8e:      	je	0x16fb9 <semver::parse::comparator+0x379>
   16f90:      	movzx	ecx, byte ptr [rcx]
   16f93:      	movzx	edx, byte ptr [rsi]
   16f96:      	sub	ecx, edx
   16f98:      	sete	cl
   16f9b:      	movzx	ecx, cl
   16f9e:      	lea	rdx, [r9 - 1]
   16fa2:      	lea	r8, [rsi + 1]
   16fa6:      	test	ecx, ecx
   16fa8:      	cmove	r8, rbx
   16fac:      	test	ecx, ecx
   16fae:      	cmove	rdx, rbx
   16fb2:      	test	r8, r8
   16fb5:      	je	0x16fb9 <semver::parse::comparator+0x379>
   16fb7:      	jmp	0x16f49 <semver::parse::comparator+0x309>
   16fb9:      	lea	rcx, [rsp + 256]
   16fc1:      	mov	dword ptr [rsp + 256], 0
   16fcc:      	mov	byte ptr [rsp + 256], 88
   16fd4:      	test	edi, edi
   16fd6:      	je	0x1700f <semver::parse::comparator+0x3cf>
   16fd8:      	movzx	ecx, byte ptr [rcx]
   16fdb:      	movzx	edx, byte ptr [rsi]
   16fde:      	sub	ecx, edx
   16fe0:      	sete	cl
   16fe3:      	movzx	ecx, cl
   16fe6:      	lea	rdx, [r9 - 1]
   16fea:      	lea	r8, [rsi + 1]
   16fee:      	test	ecx, ecx
   16ff0:      	cmove	r8, rbx
   16ff4:      	test	ecx, ecx
   16ff6:      	cmove	rdx, rbx
   16ffa:      	test	r8, r8
   16ffd:      	je	0x1700f <semver::parse::comparator+0x3cf>
   16fff:      	jmp	0x16f49 <semver::parse::comparator+0x309>
   17004:      	mov	r15d, 7
   1700a:      	jmp	0x16f52 <semver::parse::comparator+0x312>
   1700f:      	lea	rdi, [rsp + 408]
   17017:      	mov	rdx, r9
   1701a:      	mov	ecx, 1
   1701f:      	call	0x17dc0 <semver::parse::numeric_identifier>
   17024:      	mov	rdi, qword ptr [rsp + 408]
   1702c:      	mov	r8, qword ptr [rsp + 416]
   17034:      	mov	rdx, qword ptr [rsp + 424]
   1703c:      	test	r8, r8
   1703f:      	sete	al
   17042:      	movzx	eax, al
   17045:      	test	eax, eax
   17047:      	cmovne	rdx, rbx
   1704b:      	test	eax, eax
   1704d:      	jne	0x17499 <semver::parse::comparator+0x859>
   17053:      	mov	r12d, 1
   17059:      	mov	qword ptr [rsp], r15
   1705d:      	mov	qword ptr [rsp + 8], rdi
   17062:      	xor	r15d, r15d
   17065:      	mov	ecx, r12d
   17068:      	jmp	0x16d2b <semver::parse::comparator+0xeb>
   1706d:      	movzx	eax, byte ptr [rax]
   17070:      	movzx	esi, byte ptr [r8]
   17074:      	sub	eax, esi
   17076:      	je	0x1707d <semver::parse::comparator+0x43d>
   17078:      	jmp	0x16d50 <semver::parse::comparator+0x110>
   1707d:      	lea	rbp, [rdx - 1]
   17081:      	lea	r14, [r8 + 1]
   17085:      	jmp	0x16d56 <semver::parse::comparator+0x116>
   1708a:      	lea	rdx, [rsp + 248]
   17092:      	mov	dword ptr [rsp + 248], 0
   1709d:      	mov	byte ptr [rsp + 248], 42
   170a5:      	cmp	rbp, 1
   170a9:      	jb	0x170fa <semver::parse::comparator+0x4ba>
   170ab:      	movzx	edx, byte ptr [rdx]
   170ae:      	movzx	esi, byte ptr [r14]
   170b2:      	sub	edx, esi
   170b4:      	sete	sil
   170b8:      	movzx	esi, sil
   170bc:      	lea	rdx, [rbp - 1]
   170c0:      	lea	rdi, [r14 + 1]
   170c4:      	test	esi, esi
   170c6:      	cmove	rdi, rbx
   170ca:      	test	esi, esi
   170cc:      	cmove	rdx, rbx
   170d0:      	test	rdi, rdi
   170d3:      	je	0x170fa <semver::parse::comparator+0x4ba>
   170d5:      	test	r13d, r13d
   170d8:      	mov	r15d, 7
   170de:      	jne	0x170e4 <semver::parse::comparator+0x4a4>
   170e0:      	mov	r15, qword ptr [rsp]
   170e4:      	xor	r14d, r14d
   170e7:      	xor	ebp, ebp
   170e9:      	mov	qword ptr [rsp + 16], 2
   170f2:      	mov	rcx, rdx
   170f5:      	jmp	0x16d73 <semver::parse::comparator+0x133>
   170fa:      	lea	rsi, [rsp + 240]
   17102:      	mov	dword ptr [rsp + 240], 0
   1710d:      	mov	edx, 4
   17112:      	mov	edi, 120
   17117:      	call	0x16b30 <core::char::methods::encode_utf8_raw::hdb97e547fb6a957b>
   1711c:      	mov	rbx, rdx
   1711f:      	cmp	rbp, rbx
   17122:      	jae	0x17131 <semver::parse::comparator+0x4f1>
   17124:      	xor	ebx, ebx
   17126:      	xor	edx, edx
   17128:      	xor	edi, edi
   1712a:      	test	rdi, rdi
   1712d:      	je	0x171a7 <semver::parse::comparator+0x567>
   1712f:      	jmp	0x170d5 <semver::parse::comparator+0x495>
   17131:      	cmp	rbx, 1
   17135:      	je	0x1719c <semver::parse::comparator+0x55c>
   17137:      	xor	edx, edx
   17139:      	test	rbx, rbx
   1713c:      	jne	0x17163 <semver::parse::comparator+0x523>
   1713e:      	test	edx, edx
   17140:      	sete	al
   17143:      	movzx	eax, al
   17146:      	mov	rdx, rbp
   17149:      	sub	rdx, rbx
   1714c:      	lea	rdi, [r14 + rbx]
   17150:      	test	eax, eax
   17152:      	mov	ebx, 0
   17157:      	cmove	rdi, rbx
   1715b:      	test	eax, eax
   1715d:      	cmove	rdx, rbx
   17161:      	jmp	0x1712a <semver::parse::comparator+0x4ea>
   17163:      	movzx	edx, byte ptr [rax]
   17166:      	movzx	esi, byte ptr [r14]
   1716a:      	sub	edx, esi
   1716c:      	setne	sil
   17170:      	movzx	esi, sil
   17174:      	cmp	rbx, 1
   17178:      	sete	dil
   1717c:      	movzx	edi, dil
   17180:      	or	esi, edi
   17182:      	je	0x17186 <semver::parse::comparator+0x546>
   17184:      	jmp	0x1713e <semver::parse::comparator+0x4fe>
   17186:      	mov	rdi, rax
   17189:      	mov	rsi, r14
   1718c:      	mov	rdx, rbx
   1718f:      	call	0x58300 <memcmp@plt>
   17194:      	movsxd	rax, eax
   17197:      	mov	rdx, rax
   1719a:      	jmp	0x1713e <semver::parse::comparator+0x4fe>
   1719c:      	movzx	edx, byte ptr [rax]
   1719f:      	movzx	ecx, byte ptr [r14]
   171a3:      	sub	edx, ecx
   171a5:      	jmp	0x1713e <semver::parse::comparator+0x4fe>
   171a7:      	mov	edi, 88
   171ac:      	mov	rsi, r14
   171af:      	mov	rdx, rbp
   171b2:      	call	0x19b30 <_$LT$char$u20$as$u20$core..str..pattern..Pattern$GT$::strip_prefix_of::hb72a379e1224f314>
   171b7:      	mov	rdi, rax
   171ba:      	test	rdi, rdi
   171bd:      	je	0x171c4 <semver::parse::comparator+0x584>
   171bf:      	jmp	0x170d5 <semver::parse::comparator+0x495>
   171c4:      	test	r15d, r15d
   171c7:      	jne	0x1747c <semver::parse::comparator+0x83c>
   171cd:      	lea	rdi, [rsp + 384]
   171d5:      	mov	rsi, r14
   171d8:      	mov	rdx, rbp
   171db:      	mov	r13d, 2
   171e1:      	mov	ecx, r13d
   171e4:      	call	0x17dc0 <semver::parse::numeric_identifier>
   171e9:      	mov	rbp, qword ptr [rsp + 384]
   171f1:      	mov	rdi, qword ptr [rsp + 392]
   171f9:      	mov	rcx, qword ptr [rsp + 400]
   17201:      	test	rdi, rdi
   17204:      	sete	dl
   17207:      	movzx	edx, dl
   1720a:      	test	edx, edx
   1720c:      	cmovne	rcx, rbx
   17210:      	test	edx, edx
   17212:      	jne	0x1746f <semver::parse::comparator+0x82f>
   17218:      	mov	r14d, 1
   1721e:      	mov	qword ptr [rsp + 16], r13
   17223:      	jmp	0x16d6f <semver::parse::comparator+0x12f>
   17228:      	cmp	rcx, 1
   1722c:      	jbe	0x17241 <semver::parse::comparator+0x601>
   1722e:      	movzx	edx, byte ptr [rdi + 1]
   17232:      	movsx	rdx, dl
   17236:      	cmp	rdx, -64
   1723a:      	jge	0x1724b <semver::parse::comparator+0x60b>
   1723c:      	jmp	0x174b6 <semver::parse::comparator+0x876>
   17241:      	cmp	rcx, 1
   17245:      	jne	0x174b6 <semver::parse::comparator+0x876>
   1724b:      	lea	rdx, [rcx - 1]
   1724f:      	lea	rsi, [rdi + 1]
   17253:      	lea	rdi, [rsp + 360]
   1725b:      	call	0x17fd0 <semver::parse::prerelease_identifier>
   17260:      	mov	rax, qword ptr [rsp + 360]
   17268:      	mov	rcx, qword ptr [rsp + 368]
   17270:      	mov	rdx, qword ptr [rsp + 376]
   17278:      	test	rax, rax
   1727b:      	sete	sil
   1727f:      	movzx	esi, sil
   17283:      	test	esi, esi
   17285:      	cmovne	rdx, rbx
   17289:      	test	esi, esi
   1728b:      	jne	0x1730c <semver::parse::comparator+0x6cc>
   1728d:      	mov	qword ptr [rsp + 16], rax
   17292:      	mov	qword ptr [rsp + 24], rdx
   17297:      	lea	rdi, [rsp + 320]
   1729f:      	mov	qword ptr [rsp + 320], rax
   172a7:      	mov	rbx, rcx
   172aa:      	call	0x18c58 <<semver::identifier::Identifier>::is_empty>
   172af:      	and	eax, 1
   172b2:      	mov	r8d, 3
   172b8:      	test	eax, eax
   172ba:      	jne	0x172ce <semver::parse::comparator+0x68e>
   172bc:      	mov	rdi, rbx
   172bf:      	mov	rbx, qword ptr [rsp + 16]
   172c4:      	mov	rdx, qword ptr [rsp + 24]
   172c9:      	jmp	0x16dbf <semver::parse::comparator+0x17f>
   172ce:      	mov	byte ptr [rsp + 233], 3
   172d6:      	mov	byte ptr [rsp + 232], 7
   172de:      	mov	rax, qword ptr [rsp + 232]
   172e6:      	mov	qword ptr [rsp + 488], rax
   172ee:      	mov	qword ptr [rsp + 480], 2
   172fa:      	lea	rdi, [rsp + 320]
   17302:      	call	0x18d40 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   17307:      	jmp	0x16e9e <semver::parse::comparator+0x25e>
   1730c:      	mov	rbx, rcx
   1730f:      	mov	qword ptr [rsp + 488], rbx
   17317:      	mov	qword ptr [rsp + 480], 2
   17323:      	jmp	0x16e9e <semver::parse::comparator+0x25e>
   17328:      	lea	rsi, [rsp + 280]
   17330:      	mov	dword ptr [rsp + 280], 0
   1733b:      	mov	byte ptr [rsp + 280], 43
   17343:      	cmp	rdx, 1
   17347:      	jae	0x17351 <semver::parse::comparator+0x711>
   17349:      	mov	r13, r8
   1734c:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   17351:      	movzx	esi, byte ptr [rsi]
   17354:      	movzx	r9d, byte ptr [rdi]
   17358:      	sub	esi, r9d
   1735b:      	je	0x17365 <semver::parse::comparator+0x725>
   1735d:      	mov	r13, r8
   17360:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   17365:      	cmp	rdx, 1
   17369:      	jbe	0x17381 <semver::parse::comparator+0x741>
   1736b:      	movzx	esi, byte ptr [rdi + 1]
   1736f:      	movsx	rsi, sil
   17373:      	cmp	rsi, -64
   17377:      	jge	0x1738b <semver::parse::comparator+0x74b>
   17379:      	mov	rsi, rdx
   1737c:      	jmp	0x174cc <semver::parse::comparator+0x88c>
   17381:      	cmp	rdx, 1
   17385:      	jne	0x174e0 <semver::parse::comparator+0x8a0>
   1738b:      	dec	rdx
   1738e:      	lea	rsi, [rdi + 1]
   17392:      	lea	rdi, [rsp + 336]
   1739a:      	call	0x17d00 <semver::parse::build_identifier>
   1739f:      	mov	rax, qword ptr [rsp + 336]
   173a7:      	mov	r13, qword ptr [rsp + 344]
   173af:      	mov	rdx, qword ptr [rsp + 352]
   173b7:      	test	rax, rax
   173ba:      	sete	sil
   173be:      	movzx	esi, sil
   173c2:      	test	rsi, rsi
   173c5:      	mov	edi, 0
   173ca:      	cmovne	rdx, rdi
   173ce:      	test	esi, esi
   173d0:      	jne	0x17459 <semver::parse::comparator+0x819>
   173d6:      	mov	qword ptr [rsp], rdx
   173da:      	lea	rdi, [rsp + 312]
   173e2:      	mov	qword ptr [rsp + 312], rax
   173ea:      	call	0x18c58 <<semver::identifier::Identifier>::is_empty>
   173ef:      	and	eax, 1
   173f2:      	jne	0x17413 <semver::parse::comparator+0x7d3>
   173f4:      	lea	rdi, [rsp + 312]
   173fc:      	call	0x18d40 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   17401:      	mov	rdi, r13
   17404:      	mov	rdx, qword ptr [rsp]
   17408:      	mov	r13d, 4
   1740e:      	jmp	0x16dd3 <semver::parse::comparator+0x193>
   17413:      	lea	rdi, [rsp + 312]
   1741b:      	mov	byte ptr [rsp + 233], 4
   17423:      	mov	byte ptr [rsp + 232], 7
   1742b:      	mov	rax, qword ptr [rsp + 232]
   17433:      	mov	qword ptr [rsp + 488], rax
   1743b:      	mov	qword ptr [rsp + 480], 2
   17447:      	call	0x18d40 <<semver::identifier::Identifier as core::ops::drop::Drop>::drop>
   1744c:      	lea	rdi, [rsp + 328]
   17454:      	jmp	0x17302 <semver::parse::comparator+0x6c2>
   17459:      	mov	qword ptr [rsp + 488], r13
   17461:      	mov	qword ptr [rsp + 480], 2
   1746d:      	jmp	0x1744c <semver::parse::comparator+0x80c>
   1746f:      	mov	qword ptr [rsp + 488], rbp
   17477:      	jmp	0x17317 <semver::parse::comparator+0x6d7>
   1747c:      	mov	byte ptr [rsp + 232], 10
   17484:      	mov	rax, qword ptr [rsp + 232]
   1748c:      	mov	qword ptr [rsp + 488], rax
   17494:      	jmp	0x17317 <semver::parse::comparator+0x6d7>
   17499:      	mov	qword ptr [rsp + 488], rdi
   174a1:      	jmp	0x17317 <semver::parse::comparator+0x6d7>
   174a6:      	mov	r8, rax
   174a9:      	mov	qword ptr [rsp + 488], r8
   174b1:      	jmp	0x17317 <semver::parse::comparator+0x6d7>
   174b6:      	lea	r8, [rip + 270323]      # 0x594b0 <.Lkfrc_fdc2a7d9b309cc5c__RNvNtCslML9pWtLnxE_6semver5parse10comparator_alloc327>
   174bd:      	mov	rsi, rcx
   174c0:      	push	1
   174c2:      	pop	rdx
   174c3:      	call	0x55c00 <core::str::slice_error_fail::h64494ac06e4010db>
   174c8:      	xor	edi, edi
   174ca:      	xor	esi, esi
   174cc:      	push	1
   174ce:      	pop	rdx
   174cf:      	lea	r8, [rip + 270322]      # 0x594c8 <.Lkfrc_fdc2a7d9b309cc5c__RNvNtCslML9pWtLnxE_6semver5parse10comparator_alloc329>
   174d6:      	mov	rcx, rsi
   174d9:      	call	0x55c00 <core::str::slice_error_fail::h64494ac06e4010db>
   174de:      	ud2
   174e0:      	mov	rsi, rdx
   174e3:      	jmp	0x174cc <semver::parse::comparator+0x88c>
