# kfrc 文档索引

当前 `kfrc` 采用纯粹的 **CFG-SSA (`kfrc-cfg`)** 后端体系：通过 `rustc 1.94.1` 前端获得单态化 MIR，经 `kfrc-body` 转为前端无关的 Typed Body，再由三层后端（`kfrc-cfg-ir` → `kfrc-cfg-opt` / `kfrc-cfg-x64`）直接生成原生 x86-64 机器码与 ELF 目标文件（`kfrc-object`），无 LLVM / Cranelift / Sea-of-Nodes 中间层。

## 架构概览

```text
rustc MIR → kfrc-body → kfrc-cfg-ir ──┬──▶ kfrc-cfg-opt (中端优化) ──┐
                                      └──▶ kfrc-cfg-x64 (x86-64 后端) ┴──▶ kfrc-object (ELF)
```

## 目录

| 目录 / 文档 | 说明 |
| --- | --- |
| [design/README.md](design/README.md) | 架构与契约设计总览 |
| [design/cfg-v2/README.md](design/cfg-v2/README.md) | `cfg v2` 系统性概念重构与新 Crate 架构设计（参考 V8 Turboshaft + 后端分层） |
| [design/backend-v3/README.md](design/backend-v3/README.md) | `Backend v3` 下一代后端架构设计（`Shomvel/rustc` Co-Design、物理三层管线、两阶段 MIR PEA、SCEV/VPlan 向量化与逆序 ISel） |
| [design/ir/cfg-backend.md](design/ir/cfg-backend.md) | `kfrc-cfg` 语义 CFG-SSA 后端架构、优化管线与实测结果 |
| [design/frontend/body.md](design/frontend/body.md) | `kfrc-body` Typed Body 契约 |
| [design/machine/object.md](design/machine/object.md) | `kfrc-object` ELF 目标文件发射契约 |
| [design/goals/](design/goals/compile-time.md) | 编译速度、运行性能与体积目标 |
| [research/README.md](research/README.md) | 通用编译器与 rustc/LLVM 调研笔记 |

## 工程红线

1. 不支持的输入**明确报错**；不静默回退到 LLVM 或其他后端。
2. 不为通过测试而篡改 panic/overflow/target features 等语义配置。
3. 正确性以真实 x86-64 执行结果与 stock `rustc` 对拍为准。
4. 局部 pass 加速或缓存命中不代表整项目冷编译加速。
