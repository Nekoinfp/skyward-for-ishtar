#!/bin/bash
# 离线验证：官方 OS4 包 → 提取分区 → 读版本值 → 推演 keymint 版本绑定链
# 用法（在 WSL 里）:
#   bash /mnt/d/文件/work/ishtar-clean/tools/os4-offline-check.sh <os4.zip>
set -eu
cd /root/os4pkg

ZIP="${1:-os4.zip}"
URL="https://bkt-sgp-miui-ota-update-alisgp.oss-ap-southeast-1.aliyuncs.com/OS4.0.2.0.XMACNXM/ishtar-ota_full-OS4.0.2.0.XMACNXM-user-17.0-cc3b903381.zip"
TOTAL=7828075221

have=$(stat -c%s "$ZIP" 2>/dev/null || echo 0)
if [ "$have" -lt "$TOTAL" ]; then
  echo "包未完成: $have / $TOTAL" >&2
  exit 1
fi

echo "=== 1. 从 payload 提取 boot / vendor 分区镜像 ==="
. /root/.cargo/env 2>/dev/null || true
cd "/mnt/d/文件/work/ishtar-031" 2>/dev/null && PACK=target/release/skyward-pack || { PACK=/root/skyward/target/release/skyward-pack; cd /root/skyward; }

# skyward-pack stock 子命令用 unpayload 从 URL 提取分区（断点不需要，直接流式）
$PACK stock --config devices/ishtar.toml --out /root/os4pkg/stock-os4.img 2>&1 | tail -20 || true

echo "=== 2. 提取出的镜像 ==="
ls -la /root/os4pkg/*.img 2>/dev/null || echo "（无镜像产出，检查 stock 提取）"
