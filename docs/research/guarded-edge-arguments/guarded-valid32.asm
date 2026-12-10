1b050 cmp      r8, 32
1b054 jb       0x1bde0 <base64::engine::general_purpose::decode::decode_helper+0x1160>
1b05a lea      rcx, [r14 + 32]
1b05e sub      r8, 32
1b062 mov      rsi, r10
1b065 shl      rsi, 5
1b069 imul     rdi, r10, 24
1b06d inc      r10
1b070 imul     rax, r10, 24
1b074 cmp      rax, rdi
1b077 jb       0x1c1ec <base64::engine::general_purpose::decode::decode_helper+0x156c>
1b07d mov      r9, rax
1b080 sub      r9, rdi
1b083 cmp      rax, r12
1b086 ja       0x1c1ec <base64::engine::general_purpose::decode::decode_helper+0x156c>
1b08c cmp      r9, 6
1b090 jb       0x1c1a8 <base64::engine::general_purpose::decode::decode_helper+0x1528>
1b096 movzx    ebx, byte ptr [r14]
1b09a movzx    edx, byte ptr [r13 + rbx]
1b0a0 cmp      edx, 255
1b0a6 je       0x1b7c3 <base64::engine::general_purpose::decode::decode_helper+0xb43>
1b0ac shl      rdx, 58
1b0b0 movzx    ebx, byte ptr [r14 + 1]
1b0b5 movzx    r15d, byte ptr [r13 + rbx]
1b0bb cmp      r15d, 255
1b0c2 je       0x1b795 <base64::engine::general_purpose::decode::decode_helper+0xb15>
1b0c8 shl      r15, 52
1b0cc or       rdx, r15
1b0cf movzx    ebx, byte ptr [r14 + 2]
1b0d4 movzx    r15d, byte ptr [r13 + rbx]
1b0da cmp      r15d, 255
1b0e1 je       0x1b76a <base64::engine::general_purpose::decode::decode_helper+0xaea>
1b0e7 shl      r15, 46
1b0eb or       rdx, r15
1b0ee movzx    ebx, byte ptr [r14 + 3]
1b0f3 movzx    r15d, byte ptr [r13 + rbx]
1b0f9 cmp      r15d, 255
1b100 je       0x1b739 <base64::engine::general_purpose::decode::decode_helper+0xab9>
1b106 shl      r15, 40
1b10a or       rdx, r15
1b10d movzx    ebx, byte ptr [r14 + 4]
1b112 movzx    r15d, byte ptr [r13 + rbx]
1b118 cmp      r15d, 255
1b11f je       0x1b708 <base64::engine::general_purpose::decode::decode_helper+0xa88>
1b125 shl      r15, 34
1b129 or       rdx, r15
1b12c movzx    ebx, byte ptr [r14 + 5]
1b131 movzx    r15d, byte ptr [r13 + rbx]
1b137 cmp      r15d, 255
1b13e je       0x1b6da <base64::engine::general_purpose::decode::decode_helper+0xa5a>
1b144 shl      r15, 28
1b148 or       rdx, r15
1b14b movzx    ebx, byte ptr [r14 + 6]
1b150 movzx    r15d, byte ptr [r13 + rbx]
1b156 cmp      r15d, 255
1b15d je       0x1b6ac <base64::engine::general_purpose::decode::decode_helper+0xa2c>
1b163 shl      r15, 22
1b167 or       rdx, r15
1b16a movzx    ebx, byte ptr [r14 + 7]
1b16f movzx    r15d, byte ptr [r13 + rbx]
1b175 cmp      r15d, 255
1b17c je       0x1b667 <base64::engine::general_purpose::decode::decode_helper+0x9e7>
1b182 shl      r15, 16
1b186 or       rdx, r15
1b189 bswap    rdx
1b18c mov      qword ptr [rbp - 616], rdx
1b193 mov      edx, edx
1b195 mov      r15, qword ptr [rbp - 16]
1b199 mov      dword ptr [r15 + rdi], edx
1b19d movzx    edx, word ptr [rbp - 612]
1b1a4 mov      word ptr [r15 + rdi + 4], dx
1b1aa mov      byte ptr [rbp - 544], 4
1b1b1 nop      word ptr [rax + rax]
1b1ba nop      word ptr [rax + rax]
1b1c0 movzx    edx, byte ptr [rbp - 544]
1b1c7 mov      rbx, qword ptr [rbp - 543]
1b1ce mov      r15d, dword ptr [rbp - 535]
1b1d5 mov      qword ptr [rbp - 8], r15
1b1d9 movzx    r15d, word ptr [rbp - 531]
1b1e1 mov      qword ptr [rbp - 24], r15
1b1e5 movzx    r15d, byte ptr [rbp - 529]
1b1ed cmp      edx, 4
1b1f0 jne      0x1bdb2 <base64::engine::general_purpose::decode::decode_helper+0x1132>
1b1f6 lea      rdx, [rsi + 8]
1b1fa cmp      r9, 12
1b1fe jb       0x1c174 <base64::engine::general_purpose::decode::decode_helper+0x14f4>
1b204 movzx    ebx, byte ptr [r14 + 8]
1b209 movzx    r15d, byte ptr [r13 + rbx]
1b20f cmp      r15d, 255
1b216 je       0x1b97d <base64::engine::general_purpose::decode::decode_helper+0xcfd>
1b21c shl      r15, 58
1b220 movzx    edx, byte ptr [r14 + 9]
1b225 movzx    ebx, byte ptr [r13 + rdx]
1b22b cmp      ebx, 255
1b231 je       0x1b94e <base64::engine::general_purpose::decode::decode_helper+0xcce>
1b237 shl      rbx, 52
1b23b or       r15, rbx
1b23e movzx    edx, byte ptr [r14 + 10]
1b243 movzx    ebx, byte ptr [r13 + rdx]
1b249 cmp      ebx, 255
1b24f je       0x1b916 <base64::engine::general_purpose::decode::decode_helper+0xc96>
1b255 shl      rbx, 46
1b259 or       r15, rbx
1b25c movzx    edx, byte ptr [r14 + 11]
1b261 movzx    ebx, byte ptr [r13 + rdx]
1b267 cmp      ebx, 255
1b26d je       0x1b8de <base64::engine::general_purpose::decode::decode_helper+0xc5e>
1b273 shl      rbx, 40
1b277 or       r15, rbx
1b27a movzx    edx, byte ptr [r14 + 12]
1b27f movzx    ebx, byte ptr [r13 + rdx]
1b285 cmp      ebx, 255
1b28b je       0x1b8a6 <base64::engine::general_purpose::decode::decode_helper+0xc26>
1b291 shl      rbx, 34
1b295 or       r15, rbx
1b298 movzx    edx, byte ptr [r14 + 13]
1b29d movzx    ebx, byte ptr [r13 + rdx]
1b2a3 cmp      ebx, 255
1b2a9 je       0x1b871 <base64::engine::general_purpose::decode::decode_helper+0xbf1>
1b2af shl      rbx, 28
1b2b3 or       r15, rbx
1b2b6 movzx    edx, byte ptr [r14 + 14]
1b2bb movzx    ebx, byte ptr [r13 + rdx]
1b2c1 cmp      ebx, 255
1b2c7 je       0x1b83c <base64::engine::general_purpose::decode::decode_helper+0xbbc>
1b2cd shl      rbx, 22
1b2d1 or       r15, rbx
1b2d4 movzx    edx, byte ptr [r14 + 15]
1b2d9 movzx    ebx, byte ptr [r13 + rdx]
1b2df cmp      ebx, 255
1b2e5 je       0x1b7f4 <base64::engine::general_purpose::decode::decode_helper+0xb74>
1b2eb shl      rbx, 16
1b2ef or       r15, rbx
1b2f2 bswap    r15
1b2f5 mov      qword ptr [rbp - 616], r15
1b2fc mov      edx, r15d
1b2ff mov      r15, qword ptr [rbp - 16]
1b303 mov      dword ptr [r15 + rdi + 6], edx
1b308 movzx    edx, word ptr [rbp - 612]
1b30f mov      word ptr [r15 + rdi + 10], dx
1b315 mov      byte ptr [rbp - 560], 4
1b31c nop      dword ptr [rax]
1b320 movzx    edx, byte ptr [rbp - 560]
1b327 mov      rbx, qword ptr [rbp - 559]
1b32e mov      r15d, dword ptr [rbp - 551]
1b335 mov      qword ptr [rbp - 8], r15
1b339 movzx    r15d, word ptr [rbp - 547]
1b341 mov      qword ptr [rbp - 24], r15
1b345 movzx    r15d, byte ptr [rbp - 545]
1b34d cmp      edx, 4
1b350 jne      0x1bdb2 <base64::engine::general_purpose::decode::decode_helper+0x1132>
1b356 cmp      r9, 18
1b35a jb       0x1c142 <base64::engine::general_purpose::decode::decode_helper+0x14c2>
1b360 movzx    ebx, byte ptr [r14 + 16]
1b365 movzx    r15d, byte ptr [r13 + rbx]
1b36b cmp      r15d, 255
1b372 je       0x1bb35 <base64::engine::general_purpose::decode::decode_helper+0xeb5>
1b378 shl      r15, 58
1b37c movzx    edx, byte ptr [r14 + 17]
1b381 movzx    ebx, byte ptr [r13 + rdx]
1b387 cmp      ebx, 255
1b38d je       0x1bb00 <base64::engine::general_purpose::decode::decode_helper+0xe80>
1b393 shl      rbx, 52
1b397 or       r15, rbx
1b39a movzx    edx, byte ptr [r14 + 18]
1b39f movzx    ebx, byte ptr [r13 + rdx]
1b3a5 cmp      ebx, 255
1b3ab je       0x1bac8 <base64::engine::general_purpose::decode::decode_helper+0xe48>
1b3b1 shl      rbx, 46
1b3b5 or       r15, rbx
1b3b8 movzx    edx, byte ptr [r14 + 19]
1b3bd movzx    ebx, byte ptr [r13 + rdx]
1b3c3 cmp      ebx, 255
1b3c9 je       0x1ba93 <base64::engine::general_purpose::decode::decode_helper+0xe13>
1b3cf shl      rbx, 40
1b3d3 or       r15, rbx
1b3d6 movzx    edx, byte ptr [r14 + 20]
1b3db movzx    ebx, byte ptr [r13 + rdx]
1b3e1 cmp      ebx, 255
1b3e7 je       0x1ba5e <base64::engine::general_purpose::decode::decode_helper+0xdde>
1b3ed shl      rbx, 34
1b3f1 or       r15, rbx
1b3f4 movzx    edx, byte ptr [r14 + 21]
1b3f9 movzx    ebx, byte ptr [r13 + rdx]
1b3ff cmp      ebx, 255
1b405 je       0x1ba2c <base64::engine::general_purpose::decode::decode_helper+0xdac>
1b40b shl      rbx, 28
1b40f or       r15, rbx
1b412 movzx    edx, byte ptr [r14 + 22]
1b417 movzx    ebx, byte ptr [r13 + rdx]
1b41d cmp      ebx, 255
1b423 je       0x1b9ec <base64::engine::general_purpose::decode::decode_helper+0xd6c>
1b429 shl      rbx, 22
1b42d or       r15, rbx
1b430 movzx    edx, byte ptr [r14 + 23]
1b435 movzx    ebx, byte ptr [r13 + rdx]
1b43b cmp      ebx, 255
1b441 je       0x1b9ac <base64::engine::general_purpose::decode::decode_helper+0xd2c>
1b447 shl      rbx, 16
1b44b or       r15, rbx
1b44e bswap    r15
1b451 mov      qword ptr [rbp - 616], r15
1b458 mov      edx, r15d
1b45b mov      r15, qword ptr [rbp - 16]
1b45f mov      dword ptr [r15 + rdi + 12], edx
1b464 movzx    edx, word ptr [rbp - 612]
1b46b mov      word ptr [r15 + rdi + 16], dx
1b471 mov      byte ptr [rbp - 576], 4
1b478 nop      dword ptr [rax + rax]
1b480 movzx    edx, byte ptr [rbp - 576]
1b487 mov      rbx, qword ptr [rbp - 575]
1b48e mov      qword ptr [rbp - 8], rbx
1b492 mov      ebx, dword ptr [rbp - 567]
1b498 mov      qword ptr [rbp - 24], rbx
1b49c movzx    ebx, word ptr [rbp - 563]
1b4a3 mov      qword ptr [rbp - 32], rbx
1b4a7 movzx    ebx, byte ptr [rbp - 561]
1b4ae cmp      edx, 4
1b4b1 jne      0x1bd81 <base64::engine::general_purpose::decode::decode_helper+0x1101>
1b4b7 lea      rdx, [rsi + 24]
1b4bb cmp      r9, 24
1b4bf jb       0x1c10c <base64::engine::general_purpose::decode::decode_helper+0x148c>
1b4c5 mov      qword ptr [rbp - 8], rdx
1b4c9 movzx    ebx, byte ptr [r14 + 24]
1b4ce movzx    edx, byte ptr [r13 + rbx]
1b4d4 cmp      edx, 255
1b4da je       0x1bcc9 <base64::engine::general_purpose::decode::decode_helper+0x1049>
1b4e0 shl      rdx, 58
1b4e4 mov      qword ptr [rbp - 8], rdx
1b4e8 movzx    ebx, byte ptr [r14 + 25]
1b4ed movzx    edx, byte ptr [r13 + rbx]
1b4f3 cmp      edx, 255
1b4f9 je       0x1bc89 <base64::engine::general_purpose::decode::decode_helper+0x1009>
1b4ff shl      rdx, 52
1b503 mov      rbx, qword ptr [rbp - 8]
1b507 or       rbx, rdx
1b50a mov      qword ptr [rbp - 8], rbx
1b50e movzx    edx, byte ptr [r14 + 26]
1b513 movzx    ebx, byte ptr [r13 + rdx]
1b519 cmp      ebx, 255
1b51f je       0x1bc5f <base64::engine::general_purpose::decode::decode_helper+0xfdf>
1b525 shl      rbx, 46
1b529 mov      rdx, qword ptr [rbp - 8]
1b52d or       rdx, rbx
1b530 mov      qword ptr [rbp - 8], rdx
1b534 movzx    ebx, byte ptr [r14 + 27]
1b539 movzx    edx, byte ptr [r13 + rbx]
1b53f cmp      edx, 255
1b545 je       0x1bc38 <base64::engine::general_purpose::decode::decode_helper+0xfb8>
1b54b shl      rdx, 40
1b54f mov      rbx, qword ptr [rbp - 8]
1b553 or       rbx, rdx
1b556 mov      qword ptr [rbp - 8], rbx
1b55a movzx    edx, byte ptr [r14 + 28]
1b55f movzx    ebx, byte ptr [r13 + rdx]
1b565 cmp      ebx, 255
1b56b je       0x1bc11 <base64::engine::general_purpose::decode::decode_helper+0xf91>
1b571 shl      rbx, 34
1b575 mov      rdx, qword ptr [rbp - 8]
1b579 or       rdx, rbx
1b57c mov      qword ptr [rbp - 8], rdx
1b580 movzx    ebx, byte ptr [r14 + 29]
1b585 movzx    edx, byte ptr [r13 + rbx]
1b58b cmp      edx, 255
1b591 je       0x1bbea <base64::engine::general_purpose::decode::decode_helper+0xf6a>
1b597 shl      rdx, 28
1b59b mov      rbx, qword ptr [rbp - 8]
1b59f or       rbx, rdx
1b5a2 mov      qword ptr [rbp - 8], rbx
1b5a6 movzx    edx, byte ptr [r14 + 30]
1b5ab movzx    ebx, byte ptr [r13 + rdx]
1b5b1 cmp      ebx, 255
1b5b7 je       0x1bbac <base64::engine::general_purpose::decode::decode_helper+0xf2c>
1b5bd shl      rbx, 22
1b5c1 mov      rdx, qword ptr [rbp - 8]
1b5c5 or       rdx, rbx
1b5c8 movzx    ebx, byte ptr [r14 + 31]
1b5cd movzx    r14d, byte ptr [r13 + rbx]
1b5d3 cmp      r14d, 255
1b5da je       0x1bb6a <base64::engine::general_purpose::decode::decode_helper+0xeea>
1b5e0 shl      r14, 16
1b5e4 or       rdx, r14
1b5e7 bswap    rdx
1b5ea mov      qword ptr [rbp - 616], rdx
1b5f1 mov      edx, edx
1b5f3 mov      dword ptr [r15 + rdi + 18], edx
1b5f8 movzx    edx, word ptr [rbp - 612]
1b5ff mov      word ptr [r15 + rdi + 22], dx
1b605 mov      byte ptr [rbp - 592], 4
1b60c nop      dword ptr [rax]
1b610 movzx    esi, byte ptr [rbp - 592]
1b617 mov      qword ptr [rbp - 8], rsi
1b61b mov      rsi, qword ptr [rbp - 591]
1b622 mov      qword ptr [rbp - 24], rsi
1b626 mov      esi, dword ptr [rbp - 583]
1b62c mov      qword ptr [rbp - 32], rsi
1b630 movzx    esi, word ptr [rbp - 579]
1b637 mov      qword ptr [rbp - 40], rsi
1b63b movzx    esi, byte ptr [rbp - 577]
1b642 mov      qword ptr [rbp - 48], rsi
1b646 mov      rsi, qword ptr [rbp - 8]
1b64a cmp      esi, 4
1b64d jne      0x1bcfb <base64::engine::general_purpose::decode::decode_helper+0x107b>
1b653 mov      qword ptr [rbp - 32], rdi
1b657 mov      qword ptr [rbp - 40], rax
1b65b mov      qword ptr [rbp - 48], r9
1b65f mov      r14, rcx
1b662 jmp      0x1b050 <base64::engine::general_purpose::decode::decode_helper+0x3d0>
