1af74 lea      r11, [rdi + 24]
1af78 cmp      rax, r11
1af7b je       0x1b6a7 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x847>
1af81 mov      qword ptr [rsp + 72], r11
1af86 movzx    ebp, byte ptr [rdx + r14]
1af8b movzx    r11d, byte ptr [r15 + rbp]
1af90 cmp      r11, 255
1af97 je       0x1b57a <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x71a>
1af9d movzx    ebp, byte ptr [rdx + r14 + 1]
1afa3 movzx    r12d, byte ptr [r15 + rbp]
1afa8 cmp      r12, 255
1afaf je       0x1b550 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x6f0>
1afb5 mov      qword ptr [rsp + 80], rdi
1afba movzx    ebp, byte ptr [rdx + r14 + 2]
1afc0 movzx    edi, byte ptr [r15 + rbp]
1afc5 cmp      rdi, 255
1afcc je       0x1b555 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x6f5>
1afd2 movzx    ebp, byte ptr [rdx + r14 + 3]
1afd8 movzx    eax, byte ptr [r15 + rbp]
1afdd cmp      rax, 255
1afe3 je       0x1b55b <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x6fb>
1afe9 movzx    ebp, byte ptr [rdx + r14 + 4]
1afef movzx    ebx, byte ptr [r15 + rbp]
1aff4 cmp      rbx, 255
1affb je       0x1b561 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x701>
1b001 mov      rsi, r14
1b004 movzx    ebp, byte ptr [rdx + r14 + 5]
1b00a movzx    r10d, byte ptr [r15 + rbp]
1b00f cmp      r10, 255
1b016 je       0x1b567 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x707>
1b01c mov      r14, r8
1b01f movzx    ebp, byte ptr [rdx + rsi + 6]
1b024 movzx    r8d, byte ptr [r15 + rbp]
1b029 cmp      r8, 255
1b030 je       0x1b56d <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x70d>
1b036 movzx    ebp, byte ptr [rdx + rsi + 7]
1b03b movzx    r13d, byte ptr [r15 + rbp]
1b040 cmp      r13, 255
1b047 je       0x1b573 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x713>
1b04d shl      r11, 58
1b051 shl      r12, 52
1b055 or       r12, r11
1b058 shl      rdi, 46
1b05c shl      rax, 40
1b060 or       rax, rdi
1b063 or       rax, r12
1b066 shl      rbx, 34
1b06a shl      r10, 28
1b06e or       r10, rbx
1b071 shl      r8d, 22
1b075 or       r8, r10
1b078 or       r8, rax
1b07b shl      r13d, 16
1b07f or       r13, r8
1b082 bswap    r13
1b085 mov      r8, r14
1b088 mov      rdi, qword ptr [rsp + 80]
1b08d mov      dword ptr [r14 + rdi], r13d
1b091 shr      r13, 32
1b095 mov      word ptr [r14 + rdi + 4], r13w
1b09b movzx    ebp, byte ptr [rdx + rsi + 8]
1b0a0 movzx    r12d, byte ptr [r15 + rbp]
1b0a5 cmp      r12, 255
1b0ac mov      r14, rsi
1b0af je       0x1b597 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x737>
1b0b5 movzx    ebp, byte ptr [rdx + r14 + 9]
1b0bb movzx    eax, byte ptr [r15 + rbp]
1b0c0 cmp      rax, 255
1b0c6 je       0x1b5a1 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x741>
1b0cc movzx    ebp, byte ptr [rdx + r14 + 10]
1b0d2 movzx    r9d, byte ptr [r15 + rbp]
1b0d7 cmp      r9, 255
1b0de je       0x1b5ab <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x74b>
1b0e4 movzx    ebp, byte ptr [rdx + r14 + 11]
1b0ea movzx    r11d, byte ptr [r15 + rbp]
1b0ef cmp      r11, 255
1b0f6 je       0x1b5b5 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x755>
1b0fc movzx    ebp, byte ptr [rdx + r14 + 12]
1b102 movzx    esi, byte ptr [r15 + rbp]
1b107 cmp      rsi, 255
1b10e je       0x1b5bf <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x75f>
1b114 movzx    ebp, byte ptr [rdx + r14 + 13]
1b11a movzx    r13d, byte ptr [r15 + rbp]
1b11f cmp      r13, 255
1b126 je       0x1b5c9 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x769>
1b12c movzx    ebp, byte ptr [rdx + r14 + 14]
1b132 movzx    ebx, byte ptr [r15 + rbp]
1b137 cmp      rbx, 255
1b13e je       0x1b5d0 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x770>
1b144 movzx    ebp, byte ptr [rdx + r14 + 15]
1b14a movzx    ecx, byte ptr [r15 + rbp]
1b14f cmp      rcx, 255
1b156 je       0x1b5d7 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x777>
1b15c shl      r12, 58
1b160 shl      rax, 52
1b164 or       rax, r12
1b167 shl      r9, 46
1b16b shl      r11, 40
1b16f or       r11, r9
1b172 or       r11, rax
1b175 shl      rsi, 34
1b179 shl      r13, 28
1b17d or       r13, rsi
1b180 shl      ebx, 22
1b183 or       rbx, r13
1b186 or       rbx, r11
1b189 shl      ecx, 16
1b18c or       rcx, rbx
1b18f bswap    rcx
1b192 mov      dword ptr [r8 + rdi + 6], ecx
1b197 shr      rcx, 32
1b19b mov      word ptr [r8 + rdi + 10], cx
1b1a1 movzx    ebp, byte ptr [rdx + r14 + 16]
1b1a7 movzx    r12d, byte ptr [r15 + rbp]
1b1ac cmp      r12, 255
1b1b3 je       0x1b5de <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x77e>
1b1b9 movzx    ebp, byte ptr [rdx + r14 + 17]
1b1bf movzx    eax, byte ptr [r15 + rbp]
1b1c4 cmp      rax, 255
1b1ca je       0x1b5e5 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x785>
1b1d0 movzx    ebp, byte ptr [rdx + r14 + 18]
1b1d6 movzx    r9d, byte ptr [r15 + rbp]
1b1db cmp      r9, 255
1b1e2 je       0x1b5ec <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x78c>
1b1e8 movzx    ebp, byte ptr [rdx + r14 + 19]
1b1ee movzx    r11d, byte ptr [r15 + rbp]
1b1f3 cmp      r11, 255
1b1fa je       0x1b5f3 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x793>
1b200 movzx    ebp, byte ptr [rdx + r14 + 20]
1b206 movzx    esi, byte ptr [r15 + rbp]
1b20b cmp      rsi, 255
1b212 je       0x1b5fa <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x79a>
1b218 movzx    ebp, byte ptr [rdx + r14 + 21]
1b21e movzx    r13d, byte ptr [r15 + rbp]
1b223 cmp      r13, 255
1b22a je       0x1b601 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7a1>
1b230 movzx    ebp, byte ptr [rdx + r14 + 22]
1b236 movzx    ebx, byte ptr [r15 + rbp]
1b23b cmp      rbx, 255
1b242 je       0x1b608 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7a8>
1b248 movzx    ebp, byte ptr [rdx + r14 + 23]
1b24e movzx    ecx, byte ptr [r15 + rbp]
1b253 cmp      rcx, 255
1b25a je       0x1b60f <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7af>
1b260 shl      r12, 58
1b264 shl      rax, 52
1b268 or       rax, r12
1b26b shl      r9, 46
1b26f shl      r11, 40
1b273 or       r11, r9
1b276 or       r11, rax
1b279 shl      rsi, 34
1b27d shl      r13, 28
1b281 or       r13, rsi
1b284 shl      ebx, 22
1b287 or       rbx, r13
1b28a or       rbx, r11
1b28d shl      ecx, 16
1b290 or       rcx, rbx
1b293 bswap    rcx
1b296 mov      dword ptr [r8 + rdi + 12], ecx
1b29b shr      rcx, 32
1b29f mov      word ptr [r8 + rdi + 16], cx
1b2a5 movzx    ebp, byte ptr [rdx + r14 + 24]
1b2ab movzx    r12d, byte ptr [r15 + rbp]
1b2b0 cmp      r12, 255
1b2b7 je       0x1b616 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7b6>
1b2bd movzx    ebp, byte ptr [rdx + r14 + 25]
1b2c3 movzx    eax, byte ptr [r15 + rbp]
1b2c8 cmp      rax, 255
1b2ce je       0x1b61d <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7bd>
1b2d4 movzx    ebp, byte ptr [rdx + r14 + 26]
1b2da movzx    r9d, byte ptr [r15 + rbp]
1b2df cmp      r9, 255
1b2e6 je       0x1b624 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7c4>
1b2ec movzx    ebp, byte ptr [rdx + r14 + 27]
1b2f2 movzx    r11d, byte ptr [r15 + rbp]
1b2f7 cmp      r11, 255
1b2fe je       0x1b62b <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7cb>
1b304 movzx    ebp, byte ptr [rdx + r14 + 28]
1b30a movzx    ecx, byte ptr [r15 + rbp]
1b30f cmp      rcx, 255
1b316 je       0x1b632 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7d2>
1b31c movzx    ebp, byte ptr [rdx + r14 + 29]
1b322 movzx    r13d, byte ptr [r15 + rbp]
1b327 cmp      r13, 255
1b32e je       0x1b639 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7d9>
1b334 movzx    ebp, byte ptr [rdx + r14 + 30]
1b33a movzx    esi, byte ptr [r15 + rbp]
1b33f cmp      rsi, 255
1b346 je       0x1b640 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7e0>
1b34c movzx    ebp, byte ptr [rdx + r14 + 31]
1b352 movzx    ebx, byte ptr [r15 + rbp]
1b357 cmp      rbx, 255
1b35e je       0x1b647 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x7e7>
1b364 add      r14, 32
1b368 shl      r12, 58
1b36c shl      rax, 52
1b370 or       rax, r12
1b373 shl      r9, 46
1b377 shl      r11, 40
1b37b or       r11, r9
1b37e or       r11, rax
1b381 shl      rcx, 34
1b385 shl      r13, 28
1b389 or       r13, rcx
1b38c shl      esi, 22
1b38f or       rsi, r13
1b392 or       rsi, r11
1b395 shl      ebx, 16
1b398 or       rbx, rsi
1b39b bswap    rbx
1b39e mov      dword ptr [r8 + rdi + 18], ebx
1b3a3 shr      rbx, 32
1b3a7 mov      word ptr [r8 + rdi + 22], bx
1b3ad mov      rdi, qword ptr [rsp + 72]
1b3b2 mov      rsi, qword ptr [rsp + 16]
1b3b7 cmp      rsi, r14
1b3ba mov      r9, qword ptr [rsp + 48]
1b3bf mov      rcx, qword ptr [rsp + 40]
1b3c4 mov      rbx, qword ptr [rsp + 32]
1b3c9 mov      r12, qword ptr [rsp + 64]
1b3ce mov      rax, qword ptr [rsp + 56]
1b3d3 jne      0x1af74 <<base64::engine::general_purpose::GeneralPurpose as base64::engine::Engine>::internal_decode+0x114>
