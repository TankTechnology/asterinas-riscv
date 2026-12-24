# Megrez 在 Asterinas 上编译并启动内核

2026-12-24，Megrez 在默认内核 `07ff0d978` 的 Debian 桌面中，以普通用户从
`d725edda9` 的源码编译出 RISC-V 内核。板上生成的同一个 Image 先在隔离 QEMU
中通过启动检查，随后在原板通过 U-Boot 的 `booti` 从内存启动。默认启动入口保持原样。

这是一次使用预置工具链的内核自举。宿主机提供源码、锁定的依赖、OSDK 生成的
启动 crate 与链接脚本、Linux vDSO 和预编译的 RISC-V nightly。初始内存盘、
设备树、固件与 Debian 文件系统沿用已有版本。没有重新构建 Rust 编译器或完整发行版。
[前期组件测试](2026-12-24-megrez-native.md)和[离线复现步骤](../../tools/riscv/tests/native/README.md#build-the-full-kernel-in-an-asterinas-debian-session)
分别记录了前置条件和构建方法。

## 从依赖解析到启动

1. 第一次板上编译在组件宏中报 `cannot get metadata`。宏需要内核工作区和
   `Components.toml`。导出时一起处理主工作区、启动 crate 的两个锁文件和
   rust-src 自带的依赖，在空 Cargo 缓存中分别验证元数据。
2. 第一份宿主机对照镜像在 QEMU 的 `kernel/core/src/init.rs` 第 26 行
   触发 `NotIncludeAllComponent`。组件注册按文件路径中第一个 `src/` 截断，
   把导出工作区的上级目录误当成组件目录。改用注册点的 `CARGO_MANIFEST_DIR`
   匹配 Cargo 元数据里的清单目录。保留触发问题的目录结构，重新构建并通过启动检查。
3. 真机第一次构建期间还发生过一次[非预期复位](ISSUE-LIST.md#crash-001--整机意外复位待定位)。
   复位原因未确定。恢复后先传输、校验和同步输入，随后在新的可执行 tmpfs 目录
   中离线编译。两次试验的目标目录独立。
4. 直接调用 rustc 的隔离小测试找不到裸机 core。完整构建使用 `-Zbuild-std`
   从源码生成 core、alloc 和 compiler_builtins。在另一次隔离的 RISC-V 测试中，
   验证了离线元数据、rust-lld、基于 OSDK 源码的 Image 编码器和符号写入。

## 板上构建证据

| 项目 | 观测值 |
| --- | --- |
| 编译器 | rustc 1.102.0-nightly，提交 5f4effd579500175af844241eb179e756190f1e7 |
| 编译器宿主 | riscv64gc-unknown-linux-gnu |
| 目标 | riscv64imac-unknown-none-elf，Sv39，SMP=4，Release，2 个并行作业 |
| Cargo | 247 条产物记录，全部为本轮生成，含 28 个过程宏，147 个不同的裸机目标名 |
| 本次 Cargo Release 用时 | 17 分 01 秒，不含工具链准备、传输、后处理和启动 |
| ELF 入口 | 0x80200000 |
| Image | 13,641,128 字节，17,169 个符号 |
| ELF SHA-256 | `9d1967adee6b07eb97895657a3774fdc16f557cde004aa565a7e33dc7d437e3c` |
| Image SHA-256 | `72a1c07dd2c38f4c8383fccc6fcfc529c8609930e7c87110669c28b541813764` |

板上编译、链接和封装后保存 ELF、Image、Cargo JSON、版本、构建日志和摘要。
宿主机读回后重新计算两个摘要，对照构建产物分别不同。QEMU 以该 Image 启动
Debian systemd，通过 SQLite 中文写入与重新打开、Git 初始化、正常退出和
离线文件系统检查。原始磁盘镜像摘要未变化。

## 真机启动

在原板逐项校验传输 CRC、设备树与初始内存盘。一次性参数为
`megrez.one_time_trial=72a1c07dd`。13:29:39 CST 进入 `booti`，
13:29:52 桌面就绪，启动 ID 前缀 `0019146b`。通过独立的 SSH 会话读取
`/proc/version`，包含 `asterinas@megrez-native-d725edda9`。

真机测试覆盖阻塞与非阻塞 TCP、四线程首次访问、256 KiB 上传摘要、60 秒 SSH 保活
和三次重连。Firefox 新标签页执行 JavaScript 后返回 `Megrez42`，关闭测试页并恢复
原标签。桌面、浏览器和 SSH 服务无重启。图形扫描输出下溢计数为 0。
当前启动的持久化日志可读，13 个启动相关文件摘要匹配。

## Debian 日用与开发

在 browser-web 配置中增加 `cpio`、`cmake` 和 `ninja-build`。
schema 7 保留旧完整包集合的兼容性，拒绝缺失部分新增包的清单。
已在隔离副本预演安装，副本原有的包审计输出保持不变。
真机安装上述三个包，以及 cmake-data、libjsoncpp26、librhash1 和 libuv1t64，
未升级或删除已有包。检查文件摘要、`apt-get check` 和 `dpkg --audit`。

| 用例 | 真机结果 |
| --- | --- |
| cpio | 普通用户创建 newc，中文文件名及内容读回一致 |
| Python 与 Git | SQLite 中文内容提交后重新打开读取，初始化临时 Git 库 |
| CMake 与 Ninja | 旧默认内核首次构建通过，无改动时仍会再次归档链接。板编内核无改动时零重建，修改 C 文件后只重新编译一个对象，C++ 对象摘要不变。两轮 CTest 通过，输出从 42 变为 43 |
| 桌面 | Fcitx5 返回 pinyin。普通桌面会话通过 xdg-open 打开架构图副本，Firefox 返回正确标题、12 个模块及关键文字，关闭测试标签后恢复原页 |

测试没有改变 DSH 隔离环境的显示权限。桌面打开 HTML 成功不能证明 DSH 内的
浏览器启动问题已经解决。这里也没有测试外网 HTTPS、音视频或长时间稳定性。

## 回到默认桌面

试启前后分别在独立救援环境执行只读检查。两次检查中，根分区和数据分区
均返回 0。两次正常退出都记录到用户进程清退至 0、日志关闭和文件系统同步完成。
回到默认入口 `07ff0d978` 后，启动 ID 前缀为 `f6bd4f7a`。
启动后约 26 秒和 128 秒两次检查的桌面与浏览器进程一致，
相关服务没有重启，持久化日志可读，显示下溢计数为 0。
再次核对 13 个启动文件、全部新增包、三个输入归档、板编 ELF 与 Image 和两份架构图。
未修改默认内核，旧版 Ninja 的无改动重建现象仍可复现。
