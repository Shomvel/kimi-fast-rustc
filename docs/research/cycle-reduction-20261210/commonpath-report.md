# A 的两个切片：三个回退项的统一路径复测

只取 bce630b 相对 0d68067 的原文件：RET 为 memcpyopt/mod.rs、memcpyopt/return_place.rs、lowering/post_lir.rs；SUB 为 forward/sroa.rs、forward/sroa/subword.rs。每项复用所有字节相同的最终 ELF，只测每个独立哈希一次；每次以硬链接替换同一路径 /workspace/same-path/driver，实际执行原文件 inode。各轮平衡顺序、核 checksum；PMU 与墙钟单独运行，每轮运行所有唯一 ELF。置信区间为每工作负载 4,000 次配对重采样的 95% 区间。

|负载|唯一代表（同 ELF）|配对数|墙钟变化 [CI]|周期变化 [CI]|指令变化 [CI]|
|---|---|---:|---:|---:|---:|
|percent-encoding|base,sub|24|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|
|percent-encoding|atomA2,ret,combo|24|+0.87% [+0.49,+1.38]|+1.16% [-0.51,+1.83]|-0.19% [-0.19,-0.19]|
|base64:short|base|24|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|
|base64:short|atomA2,combo|24|-3.23% [-6.17,+8.03]|-2.74% [-3.46,+4.76]|-3.13% [-3.13,-3.13]|
|base64:short|ret|24|-2.13% [-8.89,-0.01]|-3.82% [-8.40,-0.88]|-3.13% [-3.13,-3.13]|
|base64:short|sub|24|+3.42% [-2.39,+15.57]|-0.10% [-1.47,+1.60]|+0.00% [-0.00,+0.00]|
|unicode-segmentation:graphemes-rev|base,sub|24|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|+0.00% [+0.00,+0.00]|
|unicode-segmentation:graphemes-rev|atomA2,ret,combo|24|+3.47% [+1.68,+4.78]|+4.50% [+1.03,+6.48]|+0.50% [+0.50,+0.50]|
