# Megrez 桌面短回归与现有系统修复

## 验收范围

12 月 24 日从干净的 `main` 提交 `cc1bb33dc` 开始。
该提交与 `cf814fc19` 的源码树一致。
两轮 QEMU 与真机内存试启使用同一份内核，
SHA-256 为 `948eca24378bfaf109c703adab09391945b334613fc4b016ccdbeb5b48224444`。
桌面初始内存盘的摘要前缀为 `fbaa6014498e`。
本次变更涉及板上 Debian 用户空间、根文件系统构建脚本和验收工具。
内核和永久启动入口保持原样。

| 环境 | 范围 | 结果 |
|---|---|---|
| 四核 Sv39 QEMU，两轮 | LTP 基础 60 项和扩展 21 项 | 每轮 81/81，分别有 386 和 137 条 TPASS |
| 同两轮 QEMU | 28 个定向探针及重放、9 个命名空间检查、TCP 下载 | 两轮顺序检查通过，未改来宾门槛 |
| 真机一次性试启 | 四核并发等待、两轮 `pselect01` 和 `nanosleep01` | 并发检查通过，28 个时长档位通过 |
| 真机网络与桌面 | TCP 阻塞和非阻塞跨页复制、256 KiB SSH 摘要、保持 60 秒、三次重连、Firefox 页面脚本 | 全部通过，恢复原标签页 |

QEMU 使用宿主 CPU 0、2、4、6，定时器容差为 1 ns。
[默认调度环境中的超时](ISSUE-LIST.md#time-001--qemu-短集两项睡眠时间超限)仍待定位。
短回归未覆盖 24 小时稳定性、无键鼠冷启动或热插拔。

## 修复已安装的系统

修复前保存了包登记信息、Fcitx 配置和原启动文件摘要。
离线包先在独立 QEMU 写入层验证，再在板上校验清单并模拟安装。
同版本重装 12 个 Rust 和依赖包，新增 `desktop-file-utils`、`xdg-utils`、
`libglib2.0-bin` 和 `libglib2.0-data`，没有升级或移除其他包。
执行 `dpkg --audit` 无输出，按 16 份包文件清单逐一校验通过。
原 `/usr/local/bin` 下的 Cargo、rustc 和 rustfmt 包装器摘要未变。

原用户的 Fcitx 组仅含美式键盘，已启用 `ActiveByDefault`。
核对磁盘配置和运行中的唯一输入组后，通过 Fcitx 控制接口向该组追加拼音。
键盘仍在第一位，运行中的默认输入法和保存的 `DefaultIM` 均为 `pinyin`。
在已有桌面会话用 GIO 打开临时文本，核对 Mousepad 进程与前台窗口后，
用模拟按键输入 `nihao` 加空格，保存后读回“你好”。
此项只验证 GTK 文本输入，未验证实体按键。

第一次保存时，Mousepad 提示无法创建自动保存目录和最近文件记录。
检查发现 `~/.local` 和 `~/.local/share` 归 root 所有。
板上只修正这两个目录的属主，保留原有权限和子文件。
[镜像脚本](../../tools/riscv/debian/rootfs/desktop_input_method.sh)
现在逐层创建桌面用户目录，避免由 root 创建中间目录后只给末级目录设置属主。
在容器内的临时 chroot 连续执行两次，检查属主、拼音默认值和插件配置均通过。

重新生成应用索引后，将[系统默认关联](../../tools/riscv/debian/rootfs/desktop_mimeapps.list)
安装到原先不存在的 `/etc/xdg/mimeapps.list`。
GIO 返回 12 项预期默认值，临时用户配置能将 PNG 从 Ristretto 改为 Firefox。
未覆盖用户的真实配置。除文本外，检查的是默认应用选择，未逐项双击打开。

## 真机开发工作流

桌面用户 1000 在 X11 的 `:0` 上运行原生 Code - OSS 1.143.0，
源码版本 `2d0b7506`，rust-analyzer 扩展 0.3.2228。
使用独立验收配置和离线测试项目。
定义跳转把光标从第 2 行移到第 1 行，编辑器追加单测后保存成功。
集成终端的 `cargo test --offline` 返回 0，`returns_answer` 通过。
退出后重新打开同一文件，内容逐字节一致。
文件 SHA-256 为 `348bf7201de56ee767a1ef30863d8f65b92af7f07520b5d14f8f814e60de1e34`。

未添加禁用沙箱的启动参数。按 `--type=renderer` 匹配进程的检查没有找到目标。
另查到 Code - OSS 的 zygote 子进程有 `NoNewPrivs=1`、`Seccomp=2`，
用户、PID 和网络命名空间与宿主进程分离。未单独确认渲染进程身份。

另用 GIO 启动 LXPanel 缓存收录的 `megrez-code-oss.desktop`，使用日常配置。
确认测试文件名、可见窗口、进程路径和 UID 后正常请求关闭，主进程已退出。
没有点击面板坐标。日志报告缺少 `native-keymap` 和 `@github/copilot-sdk`，
Agent Host 在关闭时超时。此轮未验证完整键盘布局映射或 Copilot 功能。

### 复验命令

在已安装相应工具的 Megrez 桌面中，以普通用户从仓库根目录运行。
第一项检查 Fcitx 当前组和持久配置，临时隔离 XDG 目录以验证关联优先级。
第二项分别限制 PATH 到 Debian 工具和原包装器，使用临时 HOME 和独立编译产物。
第三项会在数据分区保留验收项目与日志。

```bash
tools/riscv/apps/guest/check-desktop.sh tools/riscv/debian/rootfs/desktop_mimeapps.list
tools/riscv/apps/code-oss/check-rust.sh
sh tools/riscv/apps/code-oss/check-workbench.sh /data/workspaces/code-oss-2d0b7506
```

## 未通过的检查

启动原生编辑器期间，`polkit.service` 在 systemd 设置私有网络时返回
`225/NETWORK`，日志为 `Failed to set up network namespacing: Invalid argument`。
因此要求零失败服务的桌面总检查失败。
第 28 秒至第 275 秒间两次采样，Xorg、Openbox、LXPanel、PCManFM 和 Firefox
的 PID 一致，SSH、桌面和浏览器服务重启计数均为 0，显示下溢计数为 0。

在候选系统中，以下独立的临时服务同样返回 225。
直接创建网络命名空间并在其中启用回环接口则成功。
还需确认 systemd 初始化时哪一步返回 EINVAL。
保留授权服务的隔离设置和失败状态，未切换默认内核。

```bash
systemd-run --wait --collect --property=PrivateNetwork=yes /usr/bin/true
unshare --net -- sh -ec 'ip link set lo up && ip -brief link show lo'
```

## 返回默认系统

串口记录显示，00:40:36 开始从默认系统退出，
00:42:59 候选桌面就绪，00:49:11 请求退出候选，
00:51:05 默认系统 `07ff0d978` 的桌面再次就绪。
试启前后在救援系统中对未挂载的根分区和数据分区分别执行 `e2fsck -fn`，
四次退出码都是 0。默认启动路径下的 13 个文件摘要与试启前一致。
00:53:02 完成默认系统复核，整个试启窗口约 12 分半。
开机第 25 秒和第 127 秒的桌面进程 PID 一致，未发现失败服务。
SSH、桌面和浏览器服务均未重启，持久日志可读，根分区和数据分区同步成功。

两次启动均显示 `reboot-requested` 和 `ASTERINAS_UNCLEAN_SHUTDOWN previous_state=running`。
[状态脚本](../../tools/riscv/debian/rootfs/asterinas_boot_state.sh)在收到重启请求时
特意保留 `running`，避免在同步完成前误记为干净关机。
另从串口确认两次进程清退、日志收尾和同步均完成。
新增测试使用独立的控制台文件，覆盖可写控制台和写入失败后输出到标准输出的路径。

回到默认系统后，重新校验 16 份包清单、Fcitx 组、文件关联和用户目录。
候选系统和默认系统的 `/usr/bin`、`/usr/local/bin` 两套入口均通过了
Rust 1.85.1 工具版本检查、格式化、Clippy 与离线单测。
读取候选系统中保存的 Rust 源文件，与退出前的副本逐字节一致且摘要相同。
这次跨重启读回只检查磁盘数据，原生编辑器工作流在候选内核上验收。

容器内对桌面、根文件系统、应用矩阵、启动状态与安全重启执行了 319 项测试，
全部通过。容器缺少设备树工具，测试时临时使用宿主机的 dtc 和 fdtget 1.8.1。
本轮通过临时 chroot 检查镜像配置脚本，未重建完整 Debian 根文件系统。

本机证据目录为 `megrez-handoff-20261127/dev-20261224-YvPOG1PY/`，
位于仓库同级目录下。两轮仿真结果在 `round1/` 和 `round2/`，
串口及原生应用记录在 `trial/`，默认启动记录在 `trial/back/`，
返回后的用户空间复验在 `final/`。
