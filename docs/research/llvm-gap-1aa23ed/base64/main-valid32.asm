1b060 cmp      r8, 32
1b064 jb       0x1beb1 <base64::engine::general_purpose::decode::decode_helper+0x1231>
1b06a lea      rcx, [r14 + 32]
1b06e sub      r8, 32
1b072 mov      rsi, r10
1b075 shl      rsi, 5
1b079 imul     rdi, r10, 24
1b07d inc      r10
1b080 imul     rax, r10, 24
1b084 cmp      rax, rdi
1b087 jb       0x1c2da <base64::engine::general_purpose::decode::decode_helper+0x165a>
1b08d mov      r9, rax
1b090 sub      r9, rdi
1b093 cmp      rax, r12
1b096 ja       0x1c2da <base64::engine::general_purpose::decode::decode_helper+0x165a>
1b09c cmp      r9, 6
1b0a0 jb       0x1c296 <base64::engine::general_purpose::decode::decode_helper+0x1616>
1b0a6 movzx    ebx, byte ptr [r14]
1b0aa movzx    edx, byte ptr [r13 + rbx]
1b0b0 cmp      edx, 255
1b0b6 je       0x1b810 <base64::engine::general_purpose::decode::decode_helper+0xb90>
1b0bc shl      rdx, 58
1b0c0 movzx    ebx, byte ptr [r14 + 1]
1b0c5 movzx    r15d, byte ptr [r13 + rbx]
1b0cb cmp      r15d, 255
1b0d2 je       0x1b7e5 <base64::engine::general_purpose::decode::decode_helper+0xb65>
1b0d8 shl      r15, 52
1b0dc or       rdx, r15
1b0df movzx    ebx, byte ptr [r14 + 2]
1b0e4 movzx    r15d, byte ptr [r13 + rbx]
1b0ea cmp      r15d, 255
1b0f1 je       0x1b7ba <base64::engine::general_purpose::decode::decode_helper+0xb3a>
1b0f7 shl      r15, 46
1b0fb or       rdx, r15
1b0fe movzx    ebx, byte ptr [r14 + 3]
1b103 movzx    r15d, byte ptr [r13 + rbx]
1b109 cmp      r15d, 255
1b110 je       0x1b789 <base64::engine::general_purpose::decode::decode_helper+0xb09>
1b116 shl      r15, 40
1b11a or       rdx, r15
1b11d movzx    ebx, byte ptr [r14 + 4]
1b122 movzx    r15d, byte ptr [r13 + rbx]
1b128 cmp      r15d, 255
1b12f je       0x1b758 <base64::engine::general_purpose::decode::decode_helper+0xad8>
1b135 shl      r15, 34
1b139 or       rdx, r15
1b13c movzx    ebx, byte ptr [r14 + 5]
1b141 movzx    r15d, byte ptr [r13 + rbx]
1b147 cmp      r15d, 255
1b14e je       0x1b72a <base64::engine::general_purpose::decode::decode_helper+0xaaa>
1b154 shl      r15, 28
1b158 or       rdx, r15
1b15b movzx    ebx, byte ptr [r14 + 6]
1b160 movzx    r15d, byte ptr [r13 + rbx]
1b166 cmp      r15d, 255
1b16d je       0x1b6fc <base64::engine::general_purpose::decode::decode_helper+0xa7c>
1b173 shl      r15, 22
1b177 or       rdx, r15
1b17a movzx    ebx, byte ptr [r14 + 7]
1b17f movzx    r15d, byte ptr [r13 + rbx]
1b185 cmp      r15d, 255
1b18c je       0x1b6c0 <base64::engine::general_purpose::decode::decode_helper+0xa40>
1b192 shl      r15, 16
1b196 or       rdx, r15
1b199 bswap    rdx
1b19c mov      qword ptr [rbp - 632], rdx
1b1a3 mov      edx, edx
1b1a5 mov      r15, qword ptr [rbp - 16]
1b1a9 mov      dword ptr [r15 + rdi], edx
1b1ad movzx    edx, word ptr [rbp - 628]
1b1b4 mov      word ptr [r15 + rdi + 4], dx
1b1ba mov      byte ptr [rbp - 560], 4
1b1c1 nop      word ptr [rax + rax]
1b1ca nop      word ptr [rax + rax]
1b1d0 movzx    edx, byte ptr [rbp - 560]
1b1d7 mov      rbx, qword ptr [rbp - 559]
1b1de mov      qword ptr [rbp - 32], rbx
1b1e2 mov      r15d, dword ptr [rbp - 551]
1b1e9 movzx    ebx, word ptr [rbp - 547]
1b1f0 mov      qword ptr [rbp - 8], rbx
1b1f4 movzx    ebx, byte ptr [rbp - 545]
1b1fb cmp      edx, 4
1b1fe je       0x1b841 <base64::engine::general_purpose::decode::decode_helper+0xbc1>
1b841 mov      edx, 4
1b846 mov      qword ptr [rbp - 24], 0
1b84e mov      qword ptr [rbp - 8], 0
1b856 xor      r15d, r15d
1b859 xor      ebx, ebx
1b85b jmp      0x1b210 <base64::engine::general_purpose::decode::decode_helper+0x590>
1b210 cmp      edx, 4
1b213 jne      0x1be8c <base64::engine::general_purpose::decode::decode_helper+0x120c>
1b219 lea      rdx, [rsi + 8]
1b21d cmp      r9, 12
1b221 jb       0x1c262 <base64::engine::general_purpose::decode::decode_helper+0x15e2>
1b227 movzx    ebx, byte ptr [r14 + 8]
1b22c movzx    r15d, byte ptr [r13 + rbx]
1b232 cmp      r15d, 255
1b239 je       0x1b9f0 <base64::engine::general_purpose::decode::decode_helper+0xd70>
1b23f shl      r15, 58
1b243 movzx    edx, byte ptr [r14 + 9]
1b248 movzx    ebx, byte ptr [r13 + rdx]
1b24e cmp      ebx, 255
1b254 je       0x1b9be <base64::engine::general_purpose::decode::decode_helper+0xd3e>
1b25a shl      rbx, 52
1b25e or       r15, rbx
1b261 movzx    edx, byte ptr [r14 + 10]
1b266 movzx    ebx, byte ptr [r13 + rdx]
1b26c cmp      ebx, 255
1b272 je       0x1b986 <base64::engine::general_purpose::decode::decode_helper+0xd06>
1b278 shl      rbx, 46
1b27c or       r15, rbx
1b27f movzx    edx, byte ptr [r14 + 11]
1b284 movzx    ebx, byte ptr [r13 + rdx]
1b28a cmp      ebx, 255
1b290 je       0x1b94e <base64::engine::general_purpose::decode::decode_helper+0xcce>
1b296 shl      rbx, 40
1b29a or       r15, rbx
1b29d movzx    edx, byte ptr [r14 + 12]
1b2a2 movzx    ebx, byte ptr [r13 + rdx]
1b2a8 cmp      ebx, 255
1b2ae je       0x1b916 <base64::engine::general_purpose::decode::decode_helper+0xc96>
1b2b4 shl      rbx, 34
1b2b8 or       r15, rbx
1b2bb movzx    edx, byte ptr [r14 + 13]
1b2c0 movzx    ebx, byte ptr [r13 + rdx]
1b2c6 cmp      ebx, 255
1b2cc je       0x1b8e1 <base64::engine::general_purpose::decode::decode_helper+0xc61>
1b2d2 shl      rbx, 28
1b2d6 or       r15, rbx
1b2d9 movzx    edx, byte ptr [r14 + 14]
1b2de movzx    ebx, byte ptr [r13 + rdx]
1b2e4 cmp      ebx, 255
1b2ea je       0x1b8ac <base64::engine::general_purpose::decode::decode_helper+0xc2c>
1b2f0 shl      rbx, 22
1b2f4 or       r15, rbx
1b2f7 movzx    edx, byte ptr [r14 + 15]
1b2fc movzx    ebx, byte ptr [r13 + rdx]
1b302 cmp      ebx, 255
1b308 je       0x1b860 <base64::engine::general_purpose::decode::decode_helper+0xbe0>
1b30e shl      rbx, 16
1b312 or       r15, rbx
1b315 bswap    r15
1b318 mov      qword ptr [rbp - 632], r15
1b31f mov      edx, r15d
1b322 mov      r15, qword ptr [rbp - 16]
1b326 mov      dword ptr [r15 + rdi + 6], edx
1b32b movzx    edx, word ptr [rbp - 628]
1b332 mov      word ptr [r15 + rdi + 10], dx
1b338 mov      byte ptr [rbp - 576], 4
1b33f nop
1b340 movzx    edx, byte ptr [rbp - 576]
1b347 mov      rbx, qword ptr [rbp - 575]
1b34e mov      qword ptr [rbp - 32], rbx
1b352 mov      r15d, dword ptr [rbp - 567]
1b359 movzx    ebx, word ptr [rbp - 563]
1b360 mov      qword ptr [rbp - 8], rbx
1b364 movzx    ebx, byte ptr [rbp - 561]
1b36b cmp      edx, 4
1b36e je       0x1ba1f <base64::engine::general_purpose::decode::decode_helper+0xd9f>
1ba1f mov      edx, 4
1ba24 mov      qword ptr [rbp - 24], 0
1ba2c mov      qword ptr [rbp - 8], 0
1ba34 xor      r15d, r15d
1ba37 xor      ebx, ebx
1ba39 jmp      0x1b380 <base64::engine::general_purpose::decode::decode_helper+0x700>
1b380 cmp      edx, 4
1b383 jne      0x1be8c <base64::engine::general_purpose::decode::decode_helper+0x120c>
1b389 cmp      r9, 18
1b38d jb       0x1c230 <base64::engine::general_purpose::decode::decode_helper+0x15b0>
1b393 movzx    ebx, byte ptr [r14 + 16]
1b398 movzx    r15d, byte ptr [r13 + rbx]
1b39e cmp      r15d, 255
1b3a5 je       0x1bbc5 <base64::engine::general_purpose::decode::decode_helper+0xf45>
1b3ab shl      r15, 58
1b3af movzx    edx, byte ptr [r14 + 17]
1b3b4 movzx    ebx, byte ptr [r13 + rdx]
1b3ba cmp      ebx, 255
1b3c0 je       0x1bb90 <base64::engine::general_purpose::decode::decode_helper+0xf10>
1b3c6 shl      rbx, 52
1b3ca or       r15, rbx
1b3cd movzx    edx, byte ptr [r14 + 18]
1b3d2 movzx    ebx, byte ptr [r13 + rdx]
1b3d8 cmp      ebx, 255
1b3de je       0x1bb58 <base64::engine::general_purpose::decode::decode_helper+0xed8>
1b3e4 shl      rbx, 46
1b3e8 or       r15, rbx
1b3eb movzx    edx, byte ptr [r14 + 19]
1b3f0 movzx    ebx, byte ptr [r13 + rdx]
1b3f6 cmp      ebx, 255
1b3fc je       0x1bb23 <base64::engine::general_purpose::decode::decode_helper+0xea3>
1b402 shl      rbx, 40
1b406 or       r15, rbx
1b409 movzx    edx, byte ptr [r14 + 20]
1b40e movzx    ebx, byte ptr [r13 + rdx]
1b414 cmp      ebx, 255
1b41a je       0x1baee <base64::engine::general_purpose::decode::decode_helper+0xe6e>
1b420 shl      rbx, 34
1b424 or       r15, rbx
1b427 movzx    edx, byte ptr [r14 + 21]
1b42c movzx    ebx, byte ptr [r13 + rdx]
1b432 cmp      ebx, 255
1b438 je       0x1babc <base64::engine::general_purpose::decode::decode_helper+0xe3c>
1b43e shl      rbx, 28
1b442 or       r15, rbx
1b445 movzx    edx, byte ptr [r14 + 22]
1b44a movzx    ebx, byte ptr [r13 + rdx]
1b450 cmp      ebx, 255
1b456 je       0x1ba7c <base64::engine::general_purpose::decode::decode_helper+0xdfc>
1b45c shl      rbx, 22
1b460 or       r15, rbx
1b463 movzx    edx, byte ptr [r14 + 23]
1b468 movzx    ebx, byte ptr [r13 + rdx]
1b46e cmp      ebx, 255
1b474 je       0x1ba3e <base64::engine::general_purpose::decode::decode_helper+0xdbe>
1b47a shl      rbx, 16
1b47e or       r15, rbx
1b481 bswap    r15
1b484 mov      qword ptr [rbp - 632], r15
1b48b mov      edx, r15d
1b48e mov      r15, qword ptr [rbp - 16]
1b492 mov      dword ptr [r15 + rdi + 12], edx
1b497 movzx    edx, word ptr [rbp - 628]
1b49e mov      word ptr [r15 + rdi + 16], dx
1b4a4 mov      byte ptr [rbp - 592], 4
1b4ab nop      dword ptr [rax + rax]
1b4b0 movzx    edx, byte ptr [rbp - 592]
1b4b7 mov      rbx, qword ptr [rbp - 591]
1b4be mov      qword ptr [rbp - 24], rbx
1b4c2 mov      ebx, dword ptr [rbp - 583]
1b4c8 mov      qword ptr [rbp - 8], rbx
1b4cc movzx    ebx, word ptr [rbp - 579]
1b4d3 mov      qword ptr [rbp - 32], rbx
1b4d7 movzx    ebx, byte ptr [rbp - 577]
1b4de cmp      edx, 4
1b4e1 je       0x1bbfa <base64::engine::general_purpose::decode::decode_helper+0xf7a>
1bbfa mov      edx, 4
1bbff mov      qword ptr [rbp - 40], 0
1bc07 mov      qword ptr [rbp - 32], 0
1bc0f mov      qword ptr [rbp - 8], 0
1bc17 xor      ebx, ebx
1bc19 jmp      0x1b4f0 <base64::engine::general_purpose::decode::decode_helper+0x870>
1b4f0 cmp      edx, 4
1b4f3 jne      0x1be5b <base64::engine::general_purpose::decode::decode_helper+0x11db>
1b4f9 lea      rdx, [rsi + 24]
1b4fd cmp      r9, 24
1b501 jb       0x1c1fa <base64::engine::general_purpose::decode::decode_helper+0x157a>
1b507 mov      qword ptr [rbp - 8], rdx
1b50b movzx    ebx, byte ptr [r14 + 24]
1b510 movzx    edx, byte ptr [r13 + rbx]
1b516 cmp      edx, 255
1b51c je       0x1bd79 <base64::engine::general_purpose::decode::decode_helper+0x10f9>
1b522 shl      rdx, 58
1b526 mov      qword ptr [rbp - 8], rdx
1b52a movzx    ebx, byte ptr [r14 + 25]
1b52f movzx    edx, byte ptr [r13 + rbx]
1b535 cmp      edx, 255
1b53b je       0x1bd39 <base64::engine::general_purpose::decode::decode_helper+0x10b9>
1b541 shl      rdx, 52
1b545 mov      rbx, qword ptr [rbp - 8]
1b549 or       rbx, rdx
1b54c mov      qword ptr [rbp - 8], rbx
1b550 movzx    edx, byte ptr [r14 + 26]
1b555 movzx    ebx, byte ptr [r13 + rdx]
1b55b cmp      ebx, 255
1b561 je       0x1bd0f <base64::engine::general_purpose::decode::decode_helper+0x108f>
1b567 shl      rbx, 46
1b56b mov      rdx, qword ptr [rbp - 8]
1b56f or       rdx, rbx
1b572 mov      qword ptr [rbp - 8], rdx
1b576 movzx    ebx, byte ptr [r14 + 27]
1b57b movzx    edx, byte ptr [r13 + rbx]
1b581 cmp      edx, 255
1b587 je       0x1bce8 <base64::engine::general_purpose::decode::decode_helper+0x1068>
1b58d shl      rdx, 40
1b591 mov      rbx, qword ptr [rbp - 8]
1b595 or       rbx, rdx
1b598 mov      qword ptr [rbp - 8], rbx
1b59c movzx    edx, byte ptr [r14 + 28]
1b5a1 movzx    ebx, byte ptr [r13 + rdx]
1b5a7 cmp      ebx, 255
1b5ad je       0x1bcc1 <base64::engine::general_purpose::decode::decode_helper+0x1041>
1b5b3 shl      rbx, 34
1b5b7 mov      rdx, qword ptr [rbp - 8]
1b5bb or       rdx, rbx
1b5be mov      qword ptr [rbp - 8], rdx
1b5c2 movzx    ebx, byte ptr [r14 + 29]
1b5c7 movzx    edx, byte ptr [r13 + rbx]
1b5cd cmp      edx, 255
1b5d3 je       0x1bc9a <base64::engine::general_purpose::decode::decode_helper+0x101a>
1b5d9 shl      rdx, 28
1b5dd mov      rbx, qword ptr [rbp - 8]
1b5e1 or       rbx, rdx
1b5e4 mov      qword ptr [rbp - 8], rbx
1b5e8 movzx    edx, byte ptr [r14 + 30]
1b5ed movzx    ebx, byte ptr [r13 + rdx]
1b5f3 cmp      ebx, 255
1b5f9 je       0x1bc5c <base64::engine::general_purpose::decode::decode_helper+0xfdc>
1b5ff shl      rbx, 22
1b603 mov      rdx, qword ptr [rbp - 8]
1b607 or       rdx, rbx
1b60a movzx    ebx, byte ptr [r14 + 31]
1b60f movzx    r14d, byte ptr [r13 + rbx]
1b615 cmp      r14d, 255
1b61c je       0x1bc1e <base64::engine::general_purpose::decode::decode_helper+0xf9e>
1b622 shl      r14, 16
1b626 or       rdx, r14
1b629 bswap    rdx
1b62c mov      qword ptr [rbp - 632], rdx
1b633 mov      edx, edx
1b635 mov      dword ptr [r15 + rdi + 18], edx
1b63a movzx    edx, word ptr [rbp - 628]
1b641 mov      word ptr [r15 + rdi + 22], dx
1b647 mov      byte ptr [rbp - 608], 4
1b64e nop
1b650 movzx    esi, byte ptr [rbp - 608]
1b657 mov      qword ptr [rbp - 8], rsi
1b65b mov      rsi, qword ptr [rbp - 607]
1b662 mov      qword ptr [rbp - 32], rsi
1b666 mov      esi, dword ptr [rbp - 599]
1b66c mov      qword ptr [rbp - 24], rsi
1b670 movzx    esi, word ptr [rbp - 595]
1b677 mov      qword ptr [rbp - 40], rsi
1b67b movzx    esi, byte ptr [rbp - 593]
1b682 mov      qword ptr [rbp - 48], rsi
1b686 mov      rsi, qword ptr [rbp - 8]
1b68a cmp      esi, 4
1b68d je       0x1bdab <base64::engine::general_purpose::decode::decode_helper+0x112b>
1bdab mov      esi, 4
1bdb0 mov      qword ptr [rbp - 48], 0
1bdb8 mov      qword ptr [rbp - 40], 0
1bdc0 mov      qword ptr [rbp - 24], 0
1bdc8 mov      qword ptr [rbp - 32], 0
1bdd0 jmp      0x1b6a0 <base64::engine::general_purpose::decode::decode_helper+0xa20>
1b6a0 cmp      esi, 4
1b6a3 jne      0x1bdd5 <base64::engine::general_purpose::decode::decode_helper+0x1155>
1b6a9 mov      qword ptr [rbp - 40], rdi
1b6ad mov      qword ptr [rbp - 48], rax
1b6b1 mov      qword ptr [rbp - 144], r9
1b6b8 mov      r14, rcx
1b6bb jmp      0x1b060 <base64::engine::general_purpose::decode::decode_helper+0x3e0>
