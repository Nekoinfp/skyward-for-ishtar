# Skyward for Xiaomi 13 Ultra (ishtar)

Skyward 是一个用 Rust 写的第三方 recovery。这是它针对 **小米 13 Ultra（ishtar）**
的适配版本。

- 上游：[kirklin/skyward](https://github.com/kirklin/skyward)
- 本版本：**0.5.1**
- 机型：Xiaomi 13 Ultra（`2304FPN6DC`）
- 底包：HyperOS `OS3.0.308.0.WMACNXM` 原厂 recovery

> ⚠️ **测试版，只在一台真机上验证过。** 刷入前请自己备份原厂 recovery。

---

## 它能做什么

和原厂 recovery 一样能刷机，但界面更完整、能解开加密的数据分区。

- **点亮、触摸、中文排版**：界面是自绘的，滑动正常
- **解开 `/data`**：进「解密」页输入锁屏 PIN，内部存储和个人数据都能读
- **记住密码**：设置页打开后，下次开机自动解密，不用再输
- **安装**：`adb sideload`、内部存储、U 盘三种来源，可一次选多个包依次装，
  刷 `.img` 时能只刷指定分区和槽位
- **备份 / 恢复 / 挂载 / 文件管理 / 终端 / 双系统**：都在「高级」和各页里
- **Magisk 模块管理**：「高级 → 模块」列出 `/data/adb/modules` 里的模块，
  能开关、能删除（删除前滑动确认）
- **系统更新**：在线检查与下载
- **WLAN**：连接网络，密码可记住



## 从源码打包

```bash
# 底包：只取 recovery 分区，不下载整个 7.5 GB 包
target/release/skyward-pack stock --config devices/ishtar.toml --out stock/recovery.img

# 镜像
target/release/skyward-pack recovery \
    --stock stock/recovery.img \
    --binary target/aarch64-linux-android/release/skyward \
    --system-init target/system-init/aarch64-linux-android/release/system-init \
    --permissive-init target/system-init/aarch64-linux-android/release/permissive-init \
    --config devices/ishtar.toml \
    --font resources/fonts/MiSansVF.ttf \
    --mono resources/fonts/KirkMono-Regular.ttf \
    --mono-license resources/fonts/KirkMono-OFL.txt \
    --omapi resources/omapi \
    --out out/skyward-ishtar.img
```

## 许可

GPL-3.0-or-later，继承上游，详见 [LICENSE](LICENSE)。

上游：[kirklin/skyward](https://github.com/kirklin/skyward)。
界面字体 MiSans 与 Kirk Mono 均为 SIL OFL 1.1。
15 Ultra 的适配（本项目的代码基础）：[skyward-for-xuannyuan](https://github.com/Nekoinfp/skyward-for-xuannyuan)。
