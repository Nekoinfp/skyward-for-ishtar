# 澎湃四底包 data 解密失败：机理与修复

## 事实（全部实测/官方数据）

### 官方包数据（OS4.0.2.0.XMACNXM，ishtar 首个官方澎湃四）

离线提取官方包的分区镜像，实测每个绑定值：

```
OS_VERSION        = 17          （system build.prop: ro.build.version.release）
OS_PATCHLEVEL     = 2026-11-01  （system build.prop: ro.build.version.security_patch）
VENDOR_PATCHLEVEL = 2026-11-01  （vendor build.prop: ro.vendor.build.security_patch）
BOOT_PATCHLEVEL   = 2026-11-01  （boot AVB: com.android.build.boot.security_patch）

post-build = Xiaomi/ishtar/ishtar:17/CP2A.260605.016/OS4.0.2.0.XMACNXM
```

提取方法：`skyward-pack extract --url <官方包> boot vendor system`（HTTP 按需
取段，无需整包下载），boot 读 AVB footer 属性，vendor/system loop 挂 erofs
读 build.prop。

手机现状（OS3.0.308 官方底包 + OS4.0.36 移植系统，实测）：

```
ro.build.version.security_patch      = 2026-11-01（来自移植 system）
ro.vendor.build.security_patch       = 2026-08-01（来自 OS3 官方 vendor）
```

### 版本绑定规则（Android 官方文档）

- KeyMint 密钥绑定四个值：OS_VERSION、OS_PATCHLEVEL、VENDOR_PATCHLEVEL、BOOT_PATCHLEVEL
- 当前设备值比密钥值**新** → `begin()` 返回 `KEY_REQUIRES_UPGRADE`（-62）
- `upgradeKey()` 检查：密钥值**高于**当前设备值 → `INVALID_ARGUMENT`（不可降级，OS_VERSION→0 除外）
- bootloader 把 AVB 属性（`com.android.build.{partition}.security_patch`）传给安全世界
- **BOOT_PATCHLEVEL / VENDOR_PATCHLEVEL 由 bootloader 从 boot/vendor 的 vbmeta 传**——recovery 改不了

## 失败机理

刷了澎湃四底包后（vendor 变 2026-11 或更高）：

1. keymint 当前环境 = OS4 底包的四个补丁值
2. data 里的密钥绑定 = 刷底包前的值（OS3.0.308 时代，vendor=2026-08）
3. `begin()` → `KEY_REQUIRES_UPGRADE`（设备新于密钥，规范要求升级）
4. 我们的 `upgradeKey()` → 应当成功（密钥旧于设备，规范允许升级）
5. 升级后的 blob `begin()` → 应当成功

**旧代码的死点**在第 5 步失败时：直接 `return Err`，不重试。
失败原因是 keymint 服务启动时读的还是 recovery 的旧属性（recovery 自己的
prop.default 是 OS3 底包的），`environment::pin()` 会杀掉 keymint 让它
重读——但旧代码只在第 4 步（upgradeKey 被拒）时才 pin，第 5 步失败不 pin。

## 修复（a6e77d2）

`crates/skyward-crypto/src/keymint.rs`：升级后的密钥被拒绝时，先
`environment::pin()`（杀 keymint、以安装系统的四个版本属性重启它），
再用新服务实例重试升级后的密钥。与未升级路径（已存在的 pin+重试）对称。

```
验证：1074 项测试全过，clippy 零警告
```

## 澎湃四底包场景的完整预期链

| 步骤 | 值 | 结果 |
| --- | --- | --- |
| adopt_installed_version | 从 OS4 分区的 build.prop 读四个值 | ✅ pin 前提满足 |
| keymint 启动环境 | recovery prop.default（OS3 底包值） | ← 偏旧 |
| begin(原密钥) | 密钥绑 OS3 值 < 当前 AVB 值 | KEY_REQUIRES_UPGRADE |
| upgradeKey | 密钥旧于设备 | ✅ 成功（规范允许） |
| begin(升级后) | 密钥已绑新值，但服务环境旧 | 可能被拒 |
| **修复：pin + 重试** | 服务重读安装系统四个值 | ✅ 成功 |

## 离线验证方法（不碰手机）

1. 官方 OS4 包（7.8GB）下载中，`payload.bin` 含全部分区镜像
2. 提取 boot/vendor 镜像 → 读镜像内 build.prop 与 AVB 属性
3. 对比密钥生成环境的值，推演上表每一步
4. `skyward data --credential` 的完整链在 `skyward-crypto` 的单测里覆盖
   （60 项），binder 编排层无法单测——由包数据 + 真机最终确认

## 已知边界（无法在 recovery 侧修复的）

- 若用户把 **boot** 底包刷到比密钥绑定更**新**、又把 vendor 刷**回**旧值
  （混合底包），BOOT_PATCHLEVEL 高于密钥、VENDOR_PATCHLEVEL 低于密钥
  → upgradeKey 被拒（不可降级）→ 无解（安全世界故意如此，防回滚攻击）
- AVB 验证开启时 bootloader 传的值以签名链为准，recovery 无法影响
