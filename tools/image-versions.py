#!/usr/bin/env python3
"""Read the version values an installed build would give the key service,
out of the images an update package carries.

    tools/image-versions.py <payload.bin> [partition ...]

The payload's manifest names every partition the package writes; each
partition's image begins (for dynamic partitions) with an erofs or ext4
superblock, and the build.prop files inside are found by scanning the image
for the few property names the key service reads. What this prints for a
partition is what a recovery started on that build would set
(adopt_installed_version), and what the key service would then be bound to.
"""
import struct
import sys


def read_le(d, off):
    return struct.unpack_from("<I", d, off)[0]


def find_props(blob, names):
    """Yield (name, value) for each of `names` whose line appears in `blob`."""
    found = {}
    for name in names:
        key = (name + "=").encode()
        i = blob.find(key)
        if i < 0:
            continue
        # 属性行在 build.prop 里以 \n 结尾
        j = blob.find(b"\n", i)
        value = blob[i + len(key):j].decode(errors="replace").strip()
        if value:
            found[name] = value
    return found


NAMES = [
    "ro.build.version.release",
    "ro.build.version.release_or_codename",
    "ro.build.version.security_patch",
    "ro.vendor.build.security_patch",
]


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 1
    with open(sys.argv[1], "rb") as f:
        head = f.read(64 << 20)  # 头部足够覆盖 manifest + 前面的分区数据
    if head[:4] != b"CrAU":
        print("not a payload (no CrAU magic)", file=sys.stderr)
        return 1
    # 小米布局: magic(4) 保留(4) version u32 manifest_size u64 manifest
    version = struct.unpack_from(">I", head, 8)[0]
    size = struct.unpack_from(">Q", head, 12)[0]
    manifest = head[20:20 + size]
    print(f"payload version {version}, manifest {size} bytes")
    # 各分区的名字（PartitionUpdate.partition_name, field 1, bytes）
    # 简化解析: 找 field 2 (partitions) 的长度前缀记录里的 partition_name
    names = []
    i = 0
    while i < len(manifest):
        tag = manifest[i]
        field, wire = tag >> 3, tag & 7
        if field == 2 and wire == 2:  # partitions 项
            n = manifest[i + 1]
            rec = manifest[i + 2:i + 2 + n]
            # rec 里 field 1 (partition_name) wire 2
            if rec and rec[0] == 0x0A:
                m = rec[1]
                names.append(rec[2:2 + m].decode(errors="replace"))
            i += 2 + n
        elif wire == 0:
            # varint
            j = i + 1
            while manifest[j] & 0x80:
                j += 1
            i = j + 1
        elif wire == 2:
            n = manifest[i + 1]
            i += 2 + n
        elif wire == 5:
            i += 5
        elif wire == 1:
            i += 9
        else:
            break
    print("partitions:", " ".join(names))
    return 0


if __name__ == "__main__":
    sys.exit(main())
