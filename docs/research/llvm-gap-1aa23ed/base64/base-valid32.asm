1b150 cmp      r8, 32
1b154 jae      0x1b166 <base64::engine::general_purpose::decode::decode_helper+0x426>
1b166 lea      rdx, [rcx + 32]
1b16a sub      r8, 32
1b16e lea      rdx, [r14 + 1]
1b172 mov      qword ptr [rbp - 592], r14
1b179 mov      qword ptr [rbp - 576], 32
1b184 mov      qword ptr [rbp - 16], r8
1b188 mov      qword ptr [rbp - 24], rdx
1b18c lea      r11, [rcx + 32]
1b190 mov      qword ptr [rbp - 8], r11
1b194 mov      rdx, qword ptr [rbp - 592]
1b19b mov      r8, qword ptr [rbp - 576]
1b1a2 test     rcx, rcx
1b1a5 je       0x1bf7e <base64::engine::general_purpose::decode::decode_helper+0x123e>
1b1ab mov      r14, rdx
1b1ae shl      r14, 5
1b1b2 imul     rax, rdx, 24
1b1b6 inc      rdx
1b1b9 imul     rdx, rdx, 24
1b1bd cmp      rdx, rax
1b1c0 jb       0x1bf73 <base64::engine::general_purpose::decode::decode_helper+0x1233>
1b1c6 mov      qword ptr [rbp - 104], rax
1b1ca mov      qword ptr [rbp - 112], rdx
1b1ce mov      rsi, rdx
1b1d1 sub      rsi, rax
1b1d4 cmp      rdx, r12
1b1d7 ja       0x1bf73 <base64::engine::general_purpose::decode::decode_helper+0x1233>
1b1dd mov      qword ptr [rbp - 160], rsi
1b1e4 cmp      r8, 8
1b1e8 jb       0x1bf2f <base64::engine::general_purpose::decode::decode_helper+0x11ef>
1b1ee cmp      rsi, 6
1b1f2 jb       0x1bee8 <base64::engine::general_purpose::decode::decode_helper+0x11a8>
1b1f8 movzx    edx, byte ptr [rcx]
1b1fb movzx    r12d, byte ptr [r13 + rdx]
1b201 cmp      r12d, 255
1b208 je       0x1b446 <base64::engine::general_purpose::decode::decode_helper+0x706>
1b20e shl      r12, 58
1b212 movzx    edx, byte ptr [rcx + 1]
1b216 movzx    esi, byte ptr [r13 + rdx]
1b21c cmp      esi, 255
1b222 je       0x1b415 <base64::engine::general_purpose::decode::decode_helper+0x6d5>
1b228 shl      rsi, 52
1b22c or       r12, rsi
1b22f movzx    edx, byte ptr [rcx + 2]
1b233 movzx    esi, byte ptr [r13 + rdx]
1b239 cmp      esi, 255
1b23f je       0x1b3e7 <base64::engine::general_purpose::decode::decode_helper+0x6a7>
1b245 shl      rsi, 46
1b249 or       r12, rsi
1b24c movzx    edx, byte ptr [rcx + 3]
1b250 movzx    esi, byte ptr [r13 + rdx]
1b256 cmp      esi, 255
1b25c je       0x1b3bc <base64::engine::general_purpose::decode::decode_helper+0x67c>
1b262 shl      rsi, 40
1b266 or       r12, rsi
1b269 movzx    edx, byte ptr [rcx + 4]
1b26d movzx    esi, byte ptr [r13 + rdx]
1b273 cmp      esi, 255
1b279 je       0x1b37c <base64::engine::general_purpose::decode::decode_helper+0x63c>
1b27f shl      rsi, 34
1b283 or       r12, rsi
1b286 movzx    edx, byte ptr [rcx + 5]
1b28a movzx    esi, byte ptr [r13 + rdx]
1b290 cmp      esi, 255
1b296 je       0x1b34d <base64::engine::general_purpose::decode::decode_helper+0x60d>
1b29c shl      rsi, 28
1b2a0 or       r12, rsi
1b2a3 movzx    edx, byte ptr [rcx + 6]
1b2a7 movzx    esi, byte ptr [r13 + rdx]
1b2ad cmp      esi, 255
1b2b3 je       0x1b32c <base64::engine::general_purpose::decode::decode_helper+0x5ec>
1b2b5 shl      rsi, 22
1b2b9 or       r12, rsi
1b2bc movzx    edx, byte ptr [rcx + 7]
1b2c0 movzx    esi, byte ptr [r13 + rdx]
1b2c6 cmp      esi, 255
1b2cc je       0x1b2ff <base64::engine::general_purpose::decode::decode_helper+0x5bf>
1b2ce shl      rsi, 16
1b2d2 or       r12, rsi
1b2d5 bswap    r12
1b2d8 mov      qword ptr [rbp - 912], r12
1b2df mov      edx, r12d
1b2e2 mov      dword ptr [r15 + rax], edx
1b2e6 movzx    edx, word ptr [rbp - 908]
1b2ed mov      word ptr [r15 + rax + 4], dx
1b2f3 mov      byte ptr [rbp - 632], 4
1b2fa jmp      0x1b475 <base64::engine::general_purpose::decode::decode_helper+0x735>
1b475 movzx    edx, byte ptr [rbp - 632]
1b47c mov      rsi, qword ptr [rbp - 631]
1b483 mov      qword ptr [rbp - 40], rsi
1b487 mov      esi, dword ptr [rbp - 623]
1b48d mov      qword ptr [rbp - 48], rsi
1b491 movzx    esi, word ptr [rbp - 619]
1b498 movzx    r10d, byte ptr [rbp - 617]
1b4a0 cmp      edx, 4
1b4a3 je       0x1b4b7 <base64::engine::general_purpose::decode::decode_helper+0x777>
1b4b7 mov      edx, 4
1b4bc xor      r10d, r10d
1b4bf xor      ebx, ebx
1b4c1 xor      r12d, r12d
1b4c4 xor      esi, esi
1b4c6 cmp      edx, 4
1b4c9 jne      0x1bec1 <base64::engine::general_purpose::decode::decode_helper+0x1181>
1b4cf cmp      r8, 16
1b4d3 jb       0x1be7e <base64::engine::general_purpose::decode::decode_helper+0x113e>
1b4d9 lea      rdx, [r14 + 8]
1b4dd mov      rbx, qword ptr [rbp - 160]
1b4e4 cmp      rbx, 12
1b4e8 jb       0x1be4d <base64::engine::general_purpose::decode::decode_helper+0x110d>
1b4ee movzx    esi, byte ptr [rcx + 8]
1b4f2 movzx    r10d, byte ptr [r13 + rsi]
1b4f8 cmp      r10d, 255
1b4ff je       0x1b6bc <base64::engine::general_purpose::decode::decode_helper+0x97c>
1b505 shl      r10, 58
1b509 movzx    edx, byte ptr [rcx + 9]
1b50d movzx    esi, byte ptr [r13 + rdx]
1b513 cmp      esi, 255
1b519 je       0x1b6a4 <base64::engine::general_purpose::decode::decode_helper+0x964>
1b51f shl      rsi, 52
1b523 or       r10, rsi
1b526 movzx    edx, byte ptr [rcx + 10]
1b52a movzx    esi, byte ptr [r13 + rdx]
1b530 cmp      esi, 255
1b536 je       0x1b68c <base64::engine::general_purpose::decode::decode_helper+0x94c>
1b53c shl      rsi, 46
1b540 or       r10, rsi
1b543 movzx    edx, byte ptr [rcx + 11]
1b547 movzx    esi, byte ptr [r13 + rdx]
1b54d cmp      esi, 255
1b553 je       0x1b677 <base64::engine::general_purpose::decode::decode_helper+0x937>
1b559 shl      rsi, 40
1b55d or       r10, rsi
1b560 movzx    edx, byte ptr [rcx + 12]
1b564 movzx    esi, byte ptr [r13 + rdx]
1b56a cmp      esi, 255
1b570 je       0x1b662 <base64::engine::general_purpose::decode::decode_helper+0x922>
1b576 shl      rsi, 34
1b57a or       r10, rsi
1b57d movzx    edx, byte ptr [rcx + 13]
1b581 movzx    esi, byte ptr [r13 + rdx]
1b587 cmp      esi, 255
1b58d je       0x1b64d <base64::engine::general_purpose::decode::decode_helper+0x90d>
1b593 shl      rsi, 28
1b597 or       r10, rsi
1b59a movzx    edx, byte ptr [rcx + 14]
1b59e movzx    esi, byte ptr [r13 + rdx]
1b5a4 cmp      esi, 255
1b5aa je       0x1b638 <base64::engine::general_purpose::decode::decode_helper+0x8f8>
1b5b0 shl      rsi, 22
1b5b4 or       r10, rsi
1b5b7 movzx    edx, byte ptr [rcx + 15]
1b5bb movzx    esi, byte ptr [r13 + rdx]
1b5c1 cmp      esi, 255
1b5c7 je       0x1b5fb <base64::engine::general_purpose::decode::decode_helper+0x8bb>
1b5c9 shl      rsi, 16
1b5cd or       r10, rsi
1b5d0 bswap    r10
1b5d3 mov      qword ptr [rbp - 912], r10
1b5da mov      edx, r10d
1b5dd mov      dword ptr [r15 + rax + 6], edx
1b5e2 movzx    edx, word ptr [rbp - 908]
1b5e9 mov      word ptr [r15 + rax + 10], dx
1b5ef mov      byte ptr [rbp - 648], 4
1b5f6 jmp      0x1b6ef <base64::engine::general_purpose::decode::decode_helper+0x9af>
1b6ef movzx    edx, byte ptr [rbp - 648]
1b6f6 mov      rsi, qword ptr [rbp - 647]
1b6fd mov      r10d, dword ptr [rbp - 639]
1b704 movzx    r12d, word ptr [rbp - 635]
1b70c movzx    r9d, byte ptr [rbp - 633]
1b714 cmp      edx, 4
1b717 je       0x1b71b <base64::engine::general_purpose::decode::decode_helper+0x9db>
1b71b mov      edx, 4
1b720 xor      r9d, r9d
1b723 xor      r12d, r12d
1b726 xor      r10d, r10d
1b729 xor      esi, esi
1b72b cmp      edx, 4
1b72e jne      0x1be25 <base64::engine::general_purpose::decode::decode_helper+0x10e5>
1b734 cmp      r8, 24
1b738 jb       0x1bdff <base64::engine::general_purpose::decode::decode_helper+0x10bf>
1b73e cmp      rbx, 18
1b742 jb       0x1bde4 <base64::engine::general_purpose::decode::decode_helper+0x10a4>
1b748 movzx    esi, byte ptr [rcx + 16]
1b74c movzx    r9d, byte ptr [r13 + rsi]
1b752 cmp      r9d, 255
1b759 je       0x1b999 <base64::engine::general_purpose::decode::decode_helper+0xc59>
1b75f shl      r9, 58
1b763 movzx    edx, byte ptr [rcx + 17]
1b767 movzx    esi, byte ptr [r13 + rdx]
1b76d cmp      esi, 255
1b773 je       0x1b96f <base64::engine::general_purpose::decode::decode_helper+0xc2f>
1b779 shl      rsi, 52
1b77d or       r9, rsi
1b780 movzx    edx, byte ptr [rcx + 18]
1b784 movzx    esi, byte ptr [r13 + rdx]
1b78a cmp      esi, 255
1b790 je       0x1b948 <base64::engine::general_purpose::decode::decode_helper+0xc08>
1b796 shl      rsi, 46
1b79a or       r9, rsi
1b79d movzx    edx, byte ptr [rcx + 19]
1b7a1 movzx    esi, byte ptr [r13 + rdx]
1b7a7 cmp      esi, 255
1b7ad je       0x1b921 <base64::engine::general_purpose::decode::decode_helper+0xbe1>
1b7b3 shl      rsi, 40
1b7b7 or       r9, rsi
1b7ba movzx    edx, byte ptr [rcx + 20]
1b7be movzx    esi, byte ptr [r13 + rdx]
1b7c4 cmp      esi, 255
1b7ca je       0x1b8fa <base64::engine::general_purpose::decode::decode_helper+0xbba>
1b7d0 shl      rsi, 34
1b7d4 or       r9, rsi
1b7d7 movzx    edx, byte ptr [rcx + 21]
1b7db movzx    esi, byte ptr [r13 + rdx]
1b7e1 cmp      esi, 255
1b7e7 je       0x1b8cb <base64::engine::general_purpose::decode::decode_helper+0xb8b>
1b7ed shl      rsi, 28
1b7f1 or       r9, rsi
1b7f4 movzx    edx, byte ptr [rcx + 22]
1b7f8 movzx    esi, byte ptr [r13 + rdx]
1b7fe cmp      esi, 255
1b804 je       0x1b89c <base64::engine::general_purpose::decode::decode_helper+0xb5c>
1b80a shl      rsi, 22
1b80e or       r9, rsi
1b811 movzx    edx, byte ptr [rcx + 23]
1b815 movzx    esi, byte ptr [r13 + rdx]
1b81b cmp      esi, 255
1b821 je       0x1b855 <base64::engine::general_purpose::decode::decode_helper+0xb15>
1b823 shl      rsi, 16
1b827 or       r9, rsi
1b82a bswap    r9
1b82d mov      qword ptr [rbp - 912], r9
1b834 mov      edx, r9d
1b837 mov      dword ptr [r15 + rax + 12], edx
1b83c movzx    edx, word ptr [rbp - 908]
1b843 mov      word ptr [r15 + rax + 16], dx
1b849 mov      byte ptr [rbp - 664], 4
1b850 jmp      0x1b9cd <base64::engine::general_purpose::decode::decode_helper+0xc8d>
1b9cd movzx    edx, byte ptr [rbp - 664]
1b9d4 mov      rsi, qword ptr [rbp - 663]
1b9db mov      qword ptr [rbp - 40], rsi
1b9df mov      esi, dword ptr [rbp - 655]
1b9e5 mov      qword ptr [rbp - 48], rsi
1b9e9 movzx    esi, word ptr [rbp - 651]
1b9f0 movzx    r12d, byte ptr [rbp - 649]
1b9f8 cmp      edx, 4
1b9fb je       0x1ba0f <base64::engine::general_purpose::decode::decode_helper+0xccf>
1ba0f mov      edx, 4
1ba14 xor      r12d, r12d
1ba17 xor      r10d, r10d
1ba1a xor      r9d, r9d
1ba1d xor      esi, esi
1ba1f cmp      edx, 4
1ba22 jne      0x1bdbc <base64::engine::general_purpose::decode::decode_helper+0x107c>
1ba28 cmp      r8, 32
1ba2c jb       0x1bda9 <base64::engine::general_purpose::decode::decode_helper+0x1069>
1ba32 lea      rdx, [r14 + 24]
1ba36 cmp      rbx, 24
1ba3a jb       0x1bd7e <base64::engine::general_purpose::decode::decode_helper+0x103e>
1ba40 movzx    esi, byte ptr [rcx + 24]
1ba44 movzx    r8d, byte ptr [r13 + rsi]
1ba4a cmp      r8d, 255
1ba51 je       0x1bc94 <base64::engine::general_purpose::decode::decode_helper+0xf54>
1ba57 shl      r8, 58
1ba5b movzx    edx, byte ptr [rcx + 25]
1ba5f movzx    esi, byte ptr [r13 + rdx]
1ba65 cmp      esi, 255
1ba6b je       0x1bc6a <base64::engine::general_purpose::decode::decode_helper+0xf2a>
1ba71 shl      rsi, 52
1ba75 or       r8, rsi
1ba78 movzx    edx, byte ptr [rcx + 26]
1ba7c movzx    esi, byte ptr [r13 + rdx]
1ba82 cmp      esi, 255
1ba88 je       0x1bc43 <base64::engine::general_purpose::decode::decode_helper+0xf03>
1ba8e shl      rsi, 46
1ba92 or       r8, rsi
1ba95 movzx    edx, byte ptr [rcx + 27]
1ba99 movzx    esi, byte ptr [r13 + rdx]
1ba9f cmp      esi, 255
1baa5 je       0x1bc1c <base64::engine::general_purpose::decode::decode_helper+0xedc>
1baab shl      rsi, 40
1baaf or       r8, rsi
1bab2 movzx    edx, byte ptr [rcx + 28]
1bab6 movzx    esi, byte ptr [r13 + rdx]
1babc cmp      esi, 255
1bac2 je       0x1bbeb <base64::engine::general_purpose::decode::decode_helper+0xeab>
1bac8 shl      rsi, 34
1bacc or       r8, rsi
1bacf movzx    edx, byte ptr [rcx + 29]
1bad3 movzx    esi, byte ptr [r13 + rdx]
1bad9 cmp      esi, 255
1badf je       0x1bbbc <base64::engine::general_purpose::decode::decode_helper+0xe7c>
1bae5 shl      rsi, 28
1bae9 or       r8, rsi
1baec movzx    edx, byte ptr [rcx + 30]
1baf0 movzx    esi, byte ptr [r13 + rdx]
1baf6 cmp      esi, 255
1bafc je       0x1bb8c <base64::engine::general_purpose::decode::decode_helper+0xe4c>
1bb02 shl      rsi, 22
1bb06 or       r8, rsi
1bb09 movzx    ecx, byte ptr [rcx + 31]
1bb0d movzx    edx, byte ptr [r13 + rcx]
1bb13 cmp      edx, 255
1bb19 je       0x1bb4d <base64::engine::general_purpose::decode::decode_helper+0xe0d>
1bb1b shl      rdx, 16
1bb1f or       r8, rdx
1bb22 bswap    r8
1bb25 mov      qword ptr [rbp - 912], r8
1bb2c mov      ecx, r8d
1bb2f mov      dword ptr [r15 + rax + 18], ecx
1bb34 movzx    ecx, word ptr [rbp - 908]
1bb3b mov      word ptr [r15 + rax + 22], cx
1bb41 mov      byte ptr [rbp - 680], 4
1bb48 jmp      0x1bcc4 <base64::engine::general_purpose::decode::decode_helper+0xf84>
1bcc4 movzx    edx, byte ptr [rbp - 680]
1bccb mov      rax, qword ptr [rbp - 679]
1bcd2 mov      qword ptr [rbp - 40], rax
1bcd6 mov      eax, dword ptr [rbp - 671]
1bcdc mov      qword ptr [rbp - 48], rax
1bce0 movzx    eax, word ptr [rbp - 667]
1bce7 movzx    r8d, byte ptr [rbp - 665]
1bcef cmp      edx, 4
1bcf2 je       0x1bd06 <base64::engine::general_purpose::decode::decode_helper+0xfc6>
1bd06 mov      edx, 4
1bd0b xor      r8d, r8d
1bd0e xor      esi, esi
1bd10 xor      ecx, ecx
1bd12 xor      eax, eax
1bd14 cmp      edx, 4
1bd17 jne      0x1bd3d <base64::engine::general_purpose::decode::decode_helper+0xffd>
1bd19 mov      rcx, qword ptr [rbp - 8]
1bd1d mov      r8, qword ptr [rbp - 16]
1bd21 mov      r14, qword ptr [rbp - 24]
1bd25 mov      r12, qword ptr [rbp - 32]
1bd29 mov      rbx, qword ptr [rbp - 56]
1bd2d mov      r10, qword ptr [rbp - 64]
1bd31 mov      r9, qword ptr [rbp - 488]
1bd38 jmp      0x1b150 <base64::engine::general_purpose::decode::decode_helper+0x410>
