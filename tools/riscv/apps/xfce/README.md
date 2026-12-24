# Megrez 的 XFCE 面板与系统状态

本目录适用于已有 Openbox、LXPanel 和 PCManFM 的星绽 Debian 桌面。
安装范围仅限当前用户，保留原来的登录服务、窗口管理器和启动项。
需要 Debian 的 XFCE 面板、Whisker 菜单、Thunar、xfsettingsd、终端、任务管理器、
GTK 3 的 Python 绑定、xdotool、notify-send 和现有办公应用。
建议先从经过校验的离线软件包安装依赖。
脚本不联网，也不以 root 身份运行。

## 使用

在开发板图形终端进入本目录后执行以下命令。

```sh
./setup.sh
~/.local/bin/megrez-panel xfce
~/.local/bin/megrez-status
```

面板提供应用菜单、文件管理器、终端、Firefox、任务列表、系统托盘、设置、
工作区切换和时钟。
从应用菜单搜索「星绽」可再次切换面板或打开系统状态。
状态窗口每三秒更新磁盘、内存、网络流量和声音设备。
网络计数从系统启动起累计，不能用来判断互联网是否连通。

从「星绽 · 打开文件」选择本地文档，缺少应用或读取权限时会显示原因。
要更换默认应用，在文件上右键选择「打开方式」并设置默认程序。
配置脚本只为缺少用户选择的类型设置推荐应用，保留已有面板布局。
同名的星绽工具和应用菜单条目在再次安装时更新。
切换面板仅对当前会话生效。
要立即切回原面板，执行以下命令。

```sh
~/.local/bin/megrez-panel classic
```

切回后 XFCE 设置守护程序可继续运行到会话结束。
若 XFCE 面板没有显示，请检查 `$XDG_RUNTIME_DIR/megrez-panel.log`。
不要在有重要未保存文档时结束 Openbox 或 PCManFM 进程。

## 真机验收

`./verify-session.sh` 需要 Xvfb、xauth、dbus-run-session、scrot、
xfwm4 和 Evince。它创建独立的临时用户配置，启动两个隔离会话。
分别验证面板、菜单截图、快捷键、字体、PDF 关联、通知焦点和恢复原面板。
检查日志目录里的两组菜单和状态截图。
每轮成功时输出 `XFCE_SESSION_OK` 及序号。
最后再从真机实体显示器验证面板切换、输入法及鼠标交互。
