# 收窄返回槽的定向验证

0d680676b52f7a985fd5d1cf73a3cc67605d09a1 与固定 1.94.1 LLVM 在全新沙箱重建；此前沙箱已释放。输入文件、MIR 档位和驱动保持与 kfrc-main-three-1210 相同。此轮不把 Unicode graphemes-rev 当作盲测：它是前一轮发现的回退，用来验收修复。其余留出计时在模型锁定后执行；先做预注册 5 个库的 1,403 行 corpus、16 个 workload checksum 和 15 个主集 driver 全输出，以及 217 行 wide-integer、Adler 两个 ISA 的防越界和已有语义专项。

各候选建一次 release 后端，使用 15 个主集和 5 个留出库的真实 ELF 计算 SHA256。graphemes-rev 与 main 最终 ELF 相同则跳过测时；若与一已跑候选一致，则复用同一 ELF 样本；否则固定 CPU2、同一个实际执行路径、原 executable inode，按 15 组 AB、15 组 BA 随机打乱。每阶段 30 对：内部墙钟，再独立测全程硬件 cycles/instructions。每对比率的中位数，4,000 次成对 bootstrap。sha 相同意味着机器码变化贡献为零，不能宣称测得两份完全相同程序运行时间永远相同。

此轮候选通过定向验收后，才对锁定版做全量运行、Top20、留出与 LLVM 直接对照。所有模型变体均与同箱共同 main 基线比较。

Early = 6423fa0（取消 post-layout 的第二次 return forwarding）；Cover = 242bc70（所有写入前驱覆盖整个对象才允许）；两者均独立直接对照同一 main。

冻结版 Top20 首批每库8对，主集构建3对；若某编译组首批点估计绝对值至少2%，或该组配对区间宽度超过4个百分点且上界达到+2%，则该组在同箱再独立追加5对，分批以及合并报告。追加阶段与正式运行分离。
