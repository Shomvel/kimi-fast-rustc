# CFG v2 设计审查：类型与 SysV ABI 的复现实例

Rust 样例直接调用当前 checkout 的 v1 类型表和 CFG 校验器。C 样例用 Clang 为 Linux x86-64 生成参考汇编，覆盖宽向量栈参和纯整数变参调用。两组结果分别描述 v1 的行为和目标 ABI 的实现示例；v2 实现仍需用同一组输入验收。

从**仓库根目录**依次运行下面的命令。编译产物和标准输出放入临时目录。实测基线为 `fe6badb6b121ab4c939bb11b0f412018c46a237e`，Rust/Cargo 1.94.1、Apple Clang 15.0.0（`clang-1500.3.9.4`）；C 样例只生成汇编，不需要 x86-64 主机。

```sh
probe=docs/design/cfg-v2/review-probes
out=$(mktemp -d /tmp/kfrc-cfg-probes.XXXXXX)
```

## v1：类型 ID 与返回类型

[numeric_types.rs](numeric_types.rs) 先在只含 `Bool` 的基础表上建立 overlay，分别通过局部表和拥有该表的 `RecordedTypes` 登记 `Char`。再构造三个只有一个整数常量、一个 `Return` 的函数，交给 [`verify_function_strict`](../../../../crates/kfrc-cfg-ir/src/verify.rs)。此步骤不调用 kfrc 的代码生成器。

```sh
cargo run --manifest-path "$probe/Cargo.toml" --example numeric-types \
  --locked --offline --jobs 1 --target-dir "$out/target" > "$out/numeric-types.txt"
cat "$out/numeric-types.txt"
```

实测标准输出：

```text
base Bool: id=0 owner.shape=Bool
table.intern(Char): id=0 table.shape=Char owner.shape=Bool
owner.intern_shape(Char): id=1 owner.shape=Char
same_numeric_id=false same_owner_shape=false
return 256:u64 -> u64: verify_function_strict=Ok(())
return 255:u8 -> u8: verify_function_strict=Ok(())
return 256:u64 -> u8: verify_function_strict=Ok(())
```

局部表的 `0` 与基础表的 `0` 数值相同，前者指 `Char`，而 [`RecordedTypes::shape`](../../../../crates/kfrc-body/src/oracle.rs) 按基础表解释成 `Bool`。应交给 owner 查询的 `Char` ID 是 `owner.intern_shape` 返回的 `1`。后面三个函数中，前两个是类型一致的对照；第三个把 `u64` 常量作为 `u8` 返回，中间没有转换指令。v1 的结构校验器对三者均返回 `Ok(())`。v2 验收应单独检查返回值与函数声明的类型是否一致。

## Clang 参考：第九个宽向量参数与纯整数变参调用

```sh
clang -target x86_64-unknown-linux-gnu -O2 -S -mavx -DVECTOR_BYTES=32 \
  "$probe/outgoing-vector.c" -o "$out/outgoing-vector-32.s"
clang -target x86_64-unknown-linux-gnu -O2 -S -mavx512f -DVECTOR_BYTES=64 \
  "$probe/outgoing-vector.c" -o "$out/outgoing-vector-64.s"
clang -target x86_64-unknown-linux-gnu -O2 -S \
  "$probe/integer-varargs.c" -o "$out/integer-varargs.s"
```

[outgoing-vector.c](outgoing-vector.c) 的 `wrapper` 没有局部变量，将同一个全局向量作为九个实参传给 `sink`。前八个使用向量寄存器，第九个写入调用者的栈。两条命令生成的汇编摘录如下，顺序与实际调用一致：

| 参数宽度 | 调用前对齐栈并预留空间 | 写第九个参数 | 调用 |
|---|---|---|---|
| 32 字节 | `andq $-32, %rsp`；`subq $64, %rsp` | `vmovaps %ymm0, (%rsp)` | `callq sink@PLT` |
| 64 字节 | `andq $-64, %rsp`；`subq $128, %rsp` | `vmovaps %zmm0, (%rsp)` | `callq sink@PLT` |

即使函数没有需要对齐的局部变量，传到栈上的宽向量也对调用点提出对齐要求。其他编译器可以选择不同的栈帧大小或指令序列；验收对象是调用点的栈对齐和参数位置。

[integer-varargs.c](integer-varargs.c) 的三个函数只传整数。SysV 变参调用用 `%al` 报告已用向量实参寄存器数的上界（0 至 8）。Clang 在这三个调用点都设置 `%al = 0`：

| 函数 | 汇编摘录（按出现顺序） |
|---|---|
| `tail`（尾调） | `xorl %eax, %eax`；`jmp capture@PLT` |
| `direct`（直调） | `xorl %eax, %eax`；`callq capture@PLT` |
| `indirect`（函数指针） | `movq %rdi, %rcx`；`xorl %eax, %eax`；`callq *%rcx` |

间接调用中，Clang 先把目标地址放到 `%rcx`，因此写 `%al` 不会改变跳转目标。可以用其他寄存器实现相同约定。
