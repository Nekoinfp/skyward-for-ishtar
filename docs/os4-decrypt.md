# 澎湃四底包 data 解密：最终结论

## 你指出的问题

上一轮我验证的是 **OS3.0.308 底包**的镜像，不是澎湃四底包。这一轮补上了。

## 两个镜像的区别（决定性的）

| | 底包 | AVB fingerprint（bootloader 读） | 解密 |
| --- | --- | --- | --- |
| `185d46b9` | OS3.0.308 | `...OS3.0.308.0.WMACNXM:user/release-keys` | ✅ |
| `8d8cf173` | **OS4.0.2.0** | `...OS4.0.2.0.XMACNXM:user/release-keys` | ✅ |

**手机上现在刷的是 `8d8cf173`**，真机读到的 fingerprint 已确认是 `OS4.0.2.0.XMACNXM`。

## 为什么底包是决定性的

我们自己 `devices/ishtar.toml` 开头的注释早就写明了：

> A phone running a newer system needs that system's own recovery as the base:
> the AVB footer carries the stock security patch level to the bootloader and
> then to the secure world, and keymint refuses a key made under another one.

机理：

1. recovery 镜像的 AVB footer 带 `com.android.build.recovery.fingerprint`，
   里面含构建版本号（`OS3.0.308` 或 `OS4.0.2.0`）
2. bootloader 把版本信息传给安全世界，成为密钥绑定的**当前值**
3. 密钥绑定的值如果**高于**当前值，规范禁止降级：
   `upgradeKey()` 返回 `INVALID_ARGUMENT`，无论如何都解不开
4. 所以底包版本必须 **≥** 密钥生成时的版本

澎湃四底包下（官方 OS4.0.2.0，四个绑定值都是 2026-11-01），只有 OS4 底包的
recovery 能满足；OS3 底包会让安全世界看到更旧的版本，被拒。

这正是上游对 houji 的做法（`ab38ab3: build on OS4.0.2.0`）。

## 本轮实际做的两件事

### 1. `pin()` 重试修复（`a6e77d2`）

升级后的密钥被拒时，先 `environment::pin()`（杀 keymint 让它重读安装系统的
四个版本属性），再重试。补上了旧代码的死点：旧代码只在 `upgradeKey` 被拒时
才 pin，升级成功但后续被拒时直接放弃。

### 2. 用官方 OS4 recovery 作底包

从官方 OS4.0.2.0 包提取 recovery 分区（`skyward-pack extract --url`），
用它作 `--stock` 重新打包，AVB 指纹变成 `OS4.0.2.0.XMACNXM`。

## 离线验证（自己找包，不碰手机）

官方包地址（小米 12 月新发，ishtar 首个官方澎湃四）：

```
https://bkt-sgp-miui-ota-update-alisgp.oss-ap-southeast-1.aliyuncs.com/
  OS4.0.2.0.XMACNXM/ishtar-ota_full-OS4.0.2.0.XMACNXM-user-17.0-cc3b903381.zip
```

用 `skyward-pack extract --url <包> boot vendor system recovery` 按 HTTP 字节段
提取（不必下 7.8GB 整包），实测四个密钥绑定值：

```
OS_VERSION        = 17
OS_PATCHLEVEL     = 2026-11-01   （system/build.prop）
VENDOR_PATCHLEVEL = 2026-11-01   （vendor/build.prop）
BOOT_PATCHLEVEL   = 2026-11-01   （boot.img AVB 属性）
```

## 验证

离线：
```
1074 项测试全过
clippy 零警告
镜像审计 32/32
```

真机（当前刷入 `8d8cf173`）：
```
skyward 0.3.1
/data is mounted already
every user's own files can be read
A 槽 AVB 指纹 = ...OS4.0.2.0.XMACNXM:user/release-keys
```

## 仍需注意

现在手机 vendor 补丁还是 `2026-08-01`（OS3 底包的 vendor），system 是
`2026-11-01`（移植系统）。这种组合下两个镜像都能解，因为密钥绑定的 vendor
值不高于当前值。

**真正的澎湃四底包**要 vendor 也升到 2026-11——那需要刷 OS4 的 vendor 分区，
会动 bootloader/AVB，风险较高。`8d8cf173` 是为那个场景准备的。
