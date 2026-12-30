# Asterinas on Megrez（EIC7700X RISC-V 64）外部测试者上手指南

欢迎评测运行在 **Megrez（ESWIN EIC7700X，SiFive P550 四核 RISC-V 64 + PowerVR AXM-8-256 GPU）** 开发板上的 **Asterinas OS**。本板已预装完整桌面、PowerVR 硬件图形栈（OpenGL ES 3.2 + Vulkan 1.3）、Docker 容器、KVM/QEMU 虚拟化与一键全栈评测套件，**插电即可开测**。

---

## 1. 接线与通电（30 秒进入桌面）

1. **接显示与外设**：插入 1080p HDMI 显示器 + USB 键盘鼠标。
2. **接网络**：将网线插入千兆网口（`eth0`）。
   - 系统开机优先通过 **DHCP 自动获取 IP**。
   - 若局域网无 DHCP，自动回退到静态 IP **`58.206.232.20/24`**（网关 `58.206.232.1`）。
3. **（可选）接调试串口**：USB-TTL 串口参数为 **`115200 8N1`**，无流控。
4. **通电开机**：约 25–35 秒后，HDMI 自动进入 1920×1080 Weston（PowerVR GPU 硬件合成）桌面并打开 Firefox，同时 `sshd` 自动就绪。

---

## 2. 登录与查看本机信息

- **HDMI 桌面**：点击顶部任务栏左侧第一个图标即可打开终端（`weston-terminal`），顶部栏同时提供 Firefox、文件管理器（Thunar）和 **一键 PowerVR 3D Demo** 图标。
- **SSH 登录**：`ssh root@<开发板IP>`（登录终端或打开 `weston-terminal` 后，欢迎横幅会自动显示当前 `eth0` IP、桌面、Docker、KVM 与 GPU 状态）。
- **中文输入法**：桌面已自启 `fcitx5`。

---

## 3. 一键全栈系统评测（推荐第一步）

在终端或 SSH 中运行：

```bash
# 快速体检（约 20 秒）：内核、GPU 中断、零清理扫描输出、Vulkan 1.3 真机执行、Docker、KVM、音频、GCC
asterinas-eval --quick

# 完整评测（约 1 分钟）：额外包含 1080p 全屏 GLES 3.2 帧率与 Vulkan 1.3 4MB 硬件带宽基准
asterinas-eval --full
```

测试完成后会自动输出汇总表，并将 Markdown 报告保存到 `/root/asterinas-eval-report.md`。

---

## 4. 手动分项体验命令

- **3D GPU 硬件渲染（OpenGL ES 3.2）**：
  - 点击顶部栏花朵图标，或在终端执行：`/usr/local/bin/launch-powervr-demo.sh`
  - 1080p 全屏压测：
    ```bash
    XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 \
    LD_LIBRARY_PATH=/opt/powervr-userspace LIBGL_DRIVERS_PATH=/opt/powervr-userspace/dri \
    __EGL_VENDOR_LIBRARY_FILENAMES=/opt/powervr-userspace/pvr_egl.json \
    weston-simple-egl -f -b
    ```
- **Vulkan 1.3**：已配置 `/etc/vulkan/icd.d/img_icd.json`，标准 `libvulkan.so.1` 无需任何环境变量即可自动发现 `Device[0]: PowerVR A-Series AXM-8-256 (1.3.277)`。
- **Docker 容器（离线可用）**：
  ```bash
  docker images
  docker run --rm alpine:3.21 uname -a
  ```
- **KVM / QEMU 虚拟化**：`/dev/kvm`、`/dev/net/tun` 与 `qemu-system-riscv64` 均已就绪。
- **原生开发工具链**：`gcc`、`python3`、`git` 均已预装，可直接编译运行 RISC-V 64 程序。

---

## 5. 常用维护与安全注意事项

- **手动重启桌面**（通常无需手动操作，系统已启用 `asterinas-weston-watchdog.service` 自动守护）：
  ```bash
  /usr/local/bin/switch-desktop.sh weston
  ```
- **若换网段且无 DHCP，临时改静态 IP**：
  ```bash
  ip addr flush dev eth0 && ip addr add <你的IP>/24 dev eth0 && ip route add default via <网关>
  ```
- **安全重启**：使用 `sync && reboot`。
- **重要提示**：请勿删除或修改 `/root/boot.anchor.scr`、`/root/boot.active.scr` 或 `/root/megrez-powervr-trial.Image`，它们是本板 U-Boot 校验与防变砖启动锚点。
