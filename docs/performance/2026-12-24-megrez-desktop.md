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

## 后续夜间验收

同日 01:13 起，沿用本地单一 `main`，从 `8c16e8a0c` 复查上述问题。
默认启动仍为 `07ff0d978`，以下内核只在 RAM 试启。
用 `TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode RELEASE=1` 构建，
构建日志确认启用了优化。桌面初始内存盘的 SHA-256 为
`fbaa6014498e9525b669acf1ef732130de529ccd2508044a329c64fd7e52e2fa`。
套接字锁修复提交为 `d000e7368`，试启内核 SHA-256 为
`af2402bf2fd8f1d392bfb574923c793f42fa69cfc82163b12303e4eda0144fd3`。

### 私有网络和授权服务

在原候选 `948eca24378b` 上执行前文两条对照命令各两次。
临时服务两次都返回 225，直接创建命名空间两次都成功。
systemd 257.13 的 `setup_shareable_ns` 在共享命名空间的 UNIX 数据报套接字上
调用 `posix_lock`。在独立真机复现程序中，`strace` 记录到
`fcntl(3, F_SETLKW, {l_type=F_WRLCK, l_whence=SEEK_SET, l_start=0, l_len=0})`
返回 `EINVAL`。原实现把记录锁限制在普通 inode 句柄。

修复复用了基于 inode 的 POSIX 锁。套接字对的两端有各自的 inode。
[套接字探针](../../tools/riscv/diagnostics/socket_locks.py)
在数据报和流式套接字上检查锁冲突、查询持有者、复制描述符后关闭和重新加锁。
四核真机连续五次执行私有网络服务，全部返回 0。
服务内外网络命名空间不同，内部只有启用的回环接口，TCP 往返成功。
外部网卡和 SSH 继续可用。

保留原 polkit 单元的隔离配置。普通用户通过 D-Bus 只读枚举 77 项授权动作。
原生应用运行前后 polkit PID 不变，无失败服务和重启，未再出现 225。
验证还覆盖阻塞和非阻塞 TCP、四线程首次访问、256 KiB SSH 摘要、
持续 60 秒的会话与三次重连，以及临时 Firefox 标签页 JavaScript。
启动 ID 前缀 `05a0ba56` 下，第 30.47 秒至第 157.48 秒的五个桌面 PID
一致，显示下溢保持为 0。

### 编辑器运行时和真实输入

根据应用导入日志和固定的锁文件，
[离线打包工具](../../tools/riscv/apps/code-oss/README.md)补齐
`native-keymap`、`@github/copilot-sdk` 和 `@vscode/copilot-api`。
原应用可执行文件保持不变，重启后核对新增的 919 份文件。
只补齐 SDK 时仍缺 API，不能解决 Agent Host 六秒退出超时。
补齐后两次离线关闭的窗口耗时为 1.12、0.75 秒，
主进程分别在 2.13、2.35 秒内退出，跟踪的子进程全部消失。
仍有通道、Node DEP0169、图形和 crashpad 提示。
未登录第三方账户，未验收 Copilot 在线功能。

通过 GIO 调用可见的菜单桌面项，确认进程映射了 `keymapping.node`。
在专用测试文件上模拟输入 `[!;]`、按 Ctrl+S、重开核对字节。
在 Mousepad 与 Code - OSS 用拼音输入“你好”，切回英文后读回。
每次发键前均核对目标窗口和 PID。操作没有覆盖实体键盘或鼠标双击。

独立配置的 Code - OSS 1.143.0 通过调试管道返回唯一的工作台页面和 renderer。
页面标题与专用文件及可见 X11 窗口一致。两次查询均定位到 PID 1573。
该进程 UID 1000，NoNewPrivs 为 1，Seccomp 为 2，
用户、PID、网络命名空间为 53、54、52，与主进程 1472 不同。
结果符合[工作台验收记录](../../tools/riscv/apps/code-oss/acceptance-megrez.json)。
仅查看 `--status` 的早期尝试未建立对应关系，不计为通过。

dpkg 审计和 16 个包的清单通过。两套 Rust 入口均完成格式化、Clippy 和离线单测。
工作台的 rust-analyzer 从第 2 行跳至第 1 行，编辑保存，集成终端通过一个单测，
重开文件与保存副本一致。返回默认系统后，源文件仍逐字节一致，
SHA-256 为 `348bf7201de56ee767a1ef30863d8f65b92af7f07520b5d14f8f814e60de1e34`。

### 计时复验

同一内核和矩阵初始内存盘在四核 Sv39 QEMU 中运行。
容器限制在宿主 CPU 0、2、4、6，QEMU 定时器容差为 1 ns 时，
首次运行有 79/81 项通过。pselect01 的 1、10、25 ms 和 nanosleep01 的 10 ms 超限。
保留首次结果，随后两轮各通过 81 个 LTP、28 个定向探针和 9 个命名空间检查。
另在默认调度、容差 50000 ns 下通过一轮。未改变 LTP 阈值。仿真抖动仍需关注。

真机四核并发等待通过。相同两项 LTP 各两轮共 28 个时长档位全部通过，
含并发检查的运行耗时 34.019 秒。另在 tmpfs 执行四轮 Git、Python、SQLite
工作流，耗时 2.343 秒，完整性、日志同步和健康检查通过。

补齐离线依赖后再单独复验，真机 28 档均通过，计时测试 36.281 秒，
日常负载 2.266 秒。此时独立渲染器测试再次定位到 UID 1000 的 PID 1698，
主进程 PID 1597，三种命名空间仍分别隔离，NoNewPrivs 为 1、Seccomp 为 2。

### Firefox 下载与取消

在独立的 Firefox ESR 153.7.0 配置中运行[下载验收](../../tools/riscv/apps/guest/acceptance.md)。
服务只绑定板上 IPv4 回环地址。实际点击页面链接，64 KiB 和 8 MiB 文件均完整。
限速任务已写入 98,304 字节后取消，服务端共发出 196,608 字节，
浏览器记录为 `interrupted` 和 `USER_CANCELED`，目标和部分文件都消失。
新任务没有 Range 请求头，从头下载 8 MiB。未测断点续传。
小文件 SHA-256 为 `7daca2095d0438260fa849183dfc67faa459fdf4936e1bc91eec6b281b27e4c2`。
三个完整大文件均为 `7d212b9c884f5c77896de960ae17cc341cda43b14d6a971f34ca29ebd4badf7f`。

不限速下载完成时，进度字段仍为 1,572,864 字节。
最终文件长度、浏览器 fileSize、服务器字节数均为 8,388,608，完整摘要通过。
有尾部间隔的受控下载还要求进度计数一致。
首次在两个 WebDriver 会话间比较窗口句柄失败。保持同一会话复测，
原浏览器 PID 248、唯一标签和九项下载偏好都未改变，SSH 重连正常。

### 删除后激活目录

板上 PCManFM 1.4.0-1 使用 `libfm-gtk3-4t64 1.4.0-2+asterinas1`。
真机原库快速组第 3 轮中，图标视图已经从 25 行减为 24 行。
控件选中数一度为 0，libfm 仍返回已删除的 `00 remove`。
按 Home 后缓存仍旧，探针停止，未按 Return。
同版库在仿真中出现三次列表选中行和缓存路径不符，但最终目录均正确。
只检查最终窗口会遗漏这个差异。

`fm-standard-view.c` 将选中文件与路径的缓存清理放在有节流的通知里。
激活操作可在通知前读取这些缓存。
[候选补丁](../../tools/riscv/debian/rootfs/libfm-selection-cache.patch)
在选择发生变化时立即清除缓存，保留原来的通知节流和图标布局补丁。
另外，外部删除到达文件管理器前，模型可能仍显示 25 行。
[探针](../../tools/riscv/apps/guest/acceptance.md)在快速组直接按 Home，
记录事件，等行数减到 24 后才检查选中路径并决定是否激活，没有补按 Home。

本地包 `1.4.0-2+asterinas2` 与板上版本 SONAME 和 252 个导出符号名称一致。
临时实例映射库 SHA-256 为 `2d16a76d210b9569694b11feecb7a5203b6d280215910b96a690cdc4b1a419e4`。
仿真和真机均通过快速四轮、等待四轮。
真机快速组从 Home 到 Return 间隔 37.0–77.5 ms，等待组 701.6–703.7 ms。
列表选中行取自 GTK，图标视图用控件选中数与 libfm 公开路径。
每轮都进入预期中文目录并核对标记，测试进程退出码均为 0，原桌面 PID 不变。
未替换系统库，未复现“选择应用”对话框，不能据此认定对话框的唯一成因。

### 双 crate 工作区

在 Code - OSS 1.143.0、rust-analyzer 1.85.1 和离线扩展 0.3.2228 上，
用[工作区验收](../../tools/riscv/apps/code-oss/README.md#check-a-two-crate-workspace)
从 `cli/src/main.rs` 第 2 行跳至 `lib/src/lib.rs` 第 1 行。
扩展调用定义提供程序，再用它返回的 URI 和范围打开目标，检查实际活动文档与光标。
没有模拟 F12。仿真中直接调用编辑器命令曾超时。

真机以绝对路径运行 Cargo 包装器。两项编译产物的 fresh 均依次为 false、true、false，
执行结果为 42、42、43。第三次构建前，独立 Python 进程在同一目录写临时文件并原子替换。
编辑器没有重开文档，通过一次变更通知读到新值。
仿真中外部替换错误代码没有按时产生诊断，不能假定它会触发保存检查。
另在编辑器中输入并保存错误类型，rust-analyzer 发布了来源为 rustc 的
`mismatched types` 诊断，起点为库文件第 2 行第 5 列。
改回 43 并保存后诊断消失。集成终端执行离线工作区单测 `answer_is_43`，返回 0。
恢复默认系统后，只读核对根清单、两个 crate 的清单、Cargo.lock 和两个源文件。
六份文件的 SHA-256 均匹配。最终库源码为
`521e6a8f0084a8a32aa0eb2fe338ec8f3f5a8f7521a8289ad3ca79a4841c788a`。

### 文件关联和窗口内容

普通用户通过 GIO 打开本地样本。文本由 Mousepad 保存并读回。
[关联探针](../../tools/riscv/apps/guest/acceptance.md#open-a-local-file-through-gio)
检查 MIME 类型、默认桌面项、实际可执行文件、可见窗口和内容。
在真机再次核对 12 项默认值、临时用户覆盖及用户目录写权限。
Ristretto 和 Atril 都显示了预期的四色图案。Xarchiver 的可访问性表格中
找到唯一文件名。目录使用用户会话的默认关联解析，单独启动 PCManFM，
在其可见视图中读到完整子目录路径。所有测试窗口都已关闭，原桌面 PID 不变。
PCManFM 仍有 GFileInfo 属性和菜单分离提示。未验证文件管理器双击。

早期仿真中 Ristretto 0.13.3-1 打开 PNG 时出现 SIGSEGV。
换用私有 D-Bus 仍失败，临时可写 HOME 下能显示图片。
仿真镜像中的 `.local` 和 `.local/share` 属主为 root，
GTK 还报告写入最近文件列表时权限不足。
把仿真快照中两项目录的属主对齐真机后，
单图和混合目录里的原始 PNG 用例都通过仿真和真机复测。
这定位了环境差异，尚未单独定位 Ristretto 内部异常的根因。
两处都没有提供可选的缩略图服务。探针确认告警文本、PID 与父窗口后关闭该提示，
没有勾选忽略告警。未验证缩略图生成。

### 数据分区 WAL 和最终恢复

[并发测试](../../tools/riscv/diagnostics/workstation-wal.md)仅在
`/data/asterinas-development/users/1000` 下创建随机专用目录。
UID 1000 的读者保持空快照，另一个进程提交 16 批共 4096 行，回滚 64 个标记行。
读者仍看到 0 行，新读事务看到 4096 行。检查点结果为 0/0/0。
连接正常关闭，数据库与目录同步成功。数据文件和 WAL 等合计采样为
237,568 字节，关闭后数据库为 57,344 字节。预算为 64 MiB。

候选退出前和恢复默认系统后以只读方式重开，行数均为 4096，
`integrity_check` 均返回 ok。按主键排序的逻辑 SHA-256 均为
`7fe514b853022686a465461c68afd7d8be469dc3710117f12fd2e50852def2d2`，
与独立预期相同。再次只读验证后清理了本轮数据库和空目录。
未进行断电或故障注入。原有 tmpfs 日常负载测试限制不变。

本次夜间共做八轮一次性试启。首轮复现旧问题，
随后七轮复用同一修订内核，每轮结束均返回默认系统。
最后一轮退出时进程数降至 0，日志与文件同步完成。
救援环境对未挂载的根分区和数据分区执行 `e2fsck -fn`，均返回 0。
原默认入口 `07ff0d978` 和 13 份启动文件摘要保持不变。
最终启动 ID 为 `b995ac40-2fdd-4d0c-93d7-0f97b39018c2`。
第 26.07、128.39 秒的关键进程 PID 一致，输入法 PID 375 不变。
SSH、当前启动持久日志和桌面正常，无失败服务，显示下溢为 0。
再次核对两套 Rust 工具、16 份包清单、919 个编辑器依赖文件、
两份开发项目、拼音和 12 项默认关联。

另有两次较早的默认系统退出期间发生用户进程异常，
其中一次确认进程为 fcitx5，见[问题清单](ISSUE-LIST.md)中的 IME-002。
未把它计入候选运行时的进程退出，也未确认修复。
保留默认入口，短测不覆盖长期稳定性、外设插拔、
无键鼠冷启动和实体输入。未对新版 libfm 做系统升级和降级演练。

项目持久容器中，原 319 项和另外 23 项测试全部通过。
包括此前的六项键盘运行时与首次访问相关检查、本轮新增的十四项工具单测
以及三个工作台相关检查。设备树工具仍临时使用 dtc 和 fdtget 1.8.1。
原始记录位于仓库同级的 `megrez-handoff-20261127/night-20261224-Vg1tPc9D/`。
从 `README.md`、`progress.tsv` 和 `versions.log` 查看结果、索引和产物摘要。
