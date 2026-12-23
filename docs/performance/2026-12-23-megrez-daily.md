# Megrez 日用检查 · 2026-12-23

## 真机默认版

同一次启动下检查 `07ff0d978` 和 Debian 13.7 riscv64。
本轮保留桌面、默认入口与恢复入口，未执行系统升级、分区修复或重启。
开发测试由普通用户在 `/tmp` 的 tmpfs 中完成，未覆盖 SD 卡写入耐久性。

| 项目 | 实测结果 | 限制 |
| --- | --- | --- |
| 网络 | 校时并完成校园网认证后，连续三次 SSH、DNS 和 Debian 站点 HTTPS 成功，HTTP 200，证书验证返回 0 | 未验证掉线后自动恢复和冷启动校时 |
| 桌面 | Xorg 持有 DRM card0 及两个输入节点。Openbox、LXPanel、PCManFM、Firefox ESR 和 Fcitx5 在运行。复查时失败单元为 0 | 未验证中文跨窗口输入、粘贴或拔插 |
| Git、Python、SQLite | [工作负载](../../tools/riscv/perf/workstation_io.py) 连跑四轮。每轮提交、修改、还原并运行 Python，写入 4096 行，重开只读查询 1024 次，完整性检查成功且四份摘要相同 | 小型本地仓库 |
| 开发 | GCC 编译运行通过，Python 3.13 虚拟环境和 pip 可用，Cargo 离线编译及一个单元测试通过，格式化成功 | 未测在线依赖、内核自举。CMake 不在 PATH。VSCodium 启动器和程序存在，未启动图形会话验证沙箱 |
| 存储 | 根分区约 32 GiB，可用约 23 GiB。数据分区约 87 GiB，可用约 12 GiB | 上次崩溃后的 p2、p3 离线检查待做 |

## 文件关联

PCManFM 的数据目录包括内存中的 `/run/asterinas-tools/workstation/share`。
在普通用户环境使用相同搜索路径，通过 GIO 查询默认处理器。
系统有应用描述文件，缺少 `/usr/share/applications/mimeinfo.cache`，
也找不到 `xdg-open`、`xdg-mime` 和 `gio` 命令。

1. 最初抽查 11 类，均无默认处理器。
   在临时目录用 Debian 的 `update-desktop-database` 生成索引后，9 类能解析。
   PNG 分给 Firefox，DOCX、XLSX 分给 Xarchiver，这三项不符合预期。
2. 只在影子目录设置文本和 ZIP 的默认应用时，
   HTML 和办公文档仍会继承父类型的处理器，暂不推广这两项。
3. 对本次启动在上述内存目录的 `applications/mimeapps.list` 添加下列系统默认值。
   校验时额外设定的用户级 PNG 选择可覆盖此默认值。
   在真机原桌面搜索路径中重新查询 15 类，7 项符合配置，其他 8 项保持无默认值。
   未重启 PCManFM，已运行的窗口可能缓存旧结果。尚未实测双击或应用内打开。

```ini
[Default Applications]
application/pdf=atril.desktop;
image/png=org.xfce.ristretto.desktop;
image/jpeg=org.xfce.ristretto.desktop;
image/gif=org.xfce.ristretto.desktop;
image/bmp=org.xfce.ristretto.desktop;
image/tiff=org.xfce.ristretto.desktop;
inode/directory=pcmanfm.desktop;
```

本次配置随重启失效。长期方案需在镜像中生成标准应用索引，
为文本、网页、图片和办公文档核对实际打开的目标，保留用户自选应用。
真机未发现 `/dev/snd`，虽有 FFmpeg 和解码库，播放和音频输出仍待验收。

## Rust 包管理

`dpkg --audit` 报告 `rustfmt.list` 缺失。
另按包的 `.md5sums` 核对 `usr/bin/`、`usr/lib/riscv64-linux-gnu/` 和 `usr/lib/rustlib/`。
下表仅统计这些目录中的清单文件，未对整个系统及源码包作完整审计。

| 包 | Debian 路径缺失 | 在 /data/apps/megrez-rust-1.85.1 下校验一致 |
| --- | ---: | ---: |
| cargo | 1 | 1 |
| libstd-rust-1.85 | 1 | 1 |
| libstd-rust-dev | 27 | 27 |
| rust-analyzer | 1 | 1 |
| rust-clippy | 2 | 2 |
| rustc | 3 | 3 |
| rustfmt | 2 | 2 |

`/usr/local/bin` 的包装器使用数据分区工具链。
在临时目录用 APT 下载同版本 `rustfmt`，解包后五个文件校验均通过。
直接执行缺少 `librustc_driver-5a43dda88b5e74c5.so`。
仅给测试进程指定数据分区的库目录后，格式化成功。
APT 模拟重装上述七包的 `1.85.1+dfsg1-1+deb13u1` 版本，
计划重装 7 个，新增、升级、删除均为 0。
没有修改全局库搜索路径，也没有重装包。

后续先在可丢弃的根分区副本上重装和检查包触发器。
要求 `dpkg --audit` 无输出、上述 37 个路径校验通过，
分别使用系统 PATH 和现有包装器完成格式化、编译、单测，复查编辑器配置。
真机分区离线检查通过后再做同样的安装与复验。

## 候选版仿真

桌面控制脚本与测试使用 `2b76c1df4`，复用 `e4ff08e6a` 的 RISC-V 内核。
本轮 58 个相关单元测试通过。
三次 QEMU 使用同一内核和 initrd、独立写入层。

| 输入设备 | Xorg 已打开的输入节点 | 启动记录 | 启动满 125 秒后 | 关机后只读检查 |
| --- | ---: | --- | --- | --- |
| 无 | 0 | input-fallback | 同次启动桌面就绪 | 0，基底摘要未变 |
| virtio 键盘和指针 | 2 | input-ready | 同次启动桌面就绪 | 0，基底摘要未变 |
| 无，真机期限 | 0 | input-fallback | 同次启动桌面就绪 | 0，基底摘要未变 |

前两次内核和用户态期限分别为 355 秒和 175 秒。
第三次无输入复查按真机候选的 300 秒和 120 秒配置，
串口记录在启动 128 秒时主动执行测试关机。
三次均启动 Firefox，确认内核及用户态重启倒计时解除。
命名空间、chroot 和跨页访问探针通过，四线程分别累计完成 96 次接收和 96 次 proc 检查。
无输入分支提供显示和远程维护条件，仍需验证后插设备能否接管。
仿真未覆盖板上 USB 控制器、校园网和曾出现的意外复位。

| 候选文件 | SHA-256 |
| --- | --- |
| kernel.Image | `7d2073f8551876ecac8389935004b90af8ad24d66b9a95f3c2b2bae40802b0d7` |
| desktop.cpio.gz | `6b75ec5b53e984d563f469d4b15246defa862f8f120a2268783ec600ae7365cb` |

开发机已生成一次性启动脚本，保留 300 秒回退计时。
维护窗口内先核对串口、桌面空闲和回退入口，进入救援环境卸载后只读检查 p2、p3。
两者通过后再试启，保留串口覆盖桌面启动、SSH、开发负载与退出。
出现异常停止试验，继续跟踪[两类复位和原子上下文故障](ISSUE-LIST.md)。
