//! Partition images that come over sideload: what an image is from its
//! header and ramdisk, which partitions it can go to, and writing it to
//! them the way fastboot does.

use abootimg_oxide::binrw::io::Cursor;
use abootimg_oxide::binrw::BinRead;
use abootimg_oxide::{Header, VendorHeader};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use skyward_sys::kmsg;
use skyward_vab::Slot;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const BOOT_MAGIC: &[u8] = b"ANDROID!";
const VENDOR_BOOT_MAGIC: &[u8] = b"VNDRBOOT";
/// A dtbo image starts with this, big-endian.
const DTBO_MAGIC: &[u8] = &[0xd7, 0xb7, 0xab, 0x1e];
const VBMETA_MAGIC: &[u8] = b"AVB0";

/// A raw super image, as `lpmake` builds one, keeps a page clear and then
/// opens its geometry with this, little-endian: skyward_lp's own
/// `GEOMETRY_MAGIC`, at the offset of its `RESERVED_BYTES`.
const SUPER_GEOMETRY_MAGIC: [u8; 4] = 0x616c_4467u32.to_le_bytes();
const SUPER_GEOMETRY_AT: u64 = 4096;

/// A sparse image packs the chunks of a partition instead of holding it, and
/// is made into one as it is written, so it is no image this tells the kind
/// of.
const SPARSE_MAGIC: &[u8] = &[0x3a, 0xff, 0x26, 0xed];

/// How a ramdisk is packed, by its first bytes: LZ4 in the legacy framing
/// Android uses or the standard one, gzip, or a bare newc archive.
const LZ4_LEGACY: &[u8] = &[0x02, 0x21, 0x4c, 0x18];
const LZ4_FRAME: &[u8] = &[0x04, 0x22, 0x4d, 0x18];
const GZIP: &[u8] = &[0x1f, 0x8b];
const NEWC: &[u8] = b"070701";

/// Where a recovery's ramdisk keeps its program, now and in older layouts.
const RECOVERY_PROGRAMS: [&str; 2] = ["system/bin/recovery", "sbin/recovery"];

/// A signed image ends with a footer that locates its signature, and the
/// bootloader looks for it in the last bytes of the partition.
const FOOTER_MAGIC: &[u8] = b"AVBf";
const FOOTER_LEN: u64 = 64;

/// How much of an image is moved per call: one buffer, reused, large enough
/// that the storage has the next write ready before it is done with this one.
const CHUNK: usize = 4 << 20;

/// The longest image whose whole is read back once it is written. A boot
/// image, a dtbo, a vbmeta is small, so reading it back costs nothing worth
/// saving and the whole of it being compared is worth more. A super image is
/// many gigabytes, and reading all of it back doubles the I/O on storage
/// whose flash translation layer is still busy with the write, so only
/// windows of it are compared instead.
const VERIFY_MOST: u64 = 256 << 20;

/// How wide one such window is: one at the start of the image, one at its
/// middle, and one at its end are read back and compared.
const WINDOW: u64 = 1 << 20;

/// How much is written between two lines telling the rate, so that how fast
/// a super image went can be read off the phone's own log afterwards.
const RATE_EVERY: u64 = 1 << 30;

/// The name a logical partition is mapped under for the write alone, as
/// `skyward_vab::map_whole` is asked for it. An image written through such a
/// mapping is a filesystem, not a partition of the phone.
pub const FLASH_MAPPING: &str = "skyward-flash-";

/// What the image being written is: a partition of the phone, or a filesystem
/// for one of super's logical partitions.
///
/// A partition image is a boot image or an update of the whole partition, so
/// fastboot's rule for a signed image applies and the range written may be
/// discarded first. A filesystem image is neither: its AVB footer, if it has
/// one, belongs where it is, and a sparse filesystem leaves untouched
/// everything its chunks do not reach.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Partition,
    Logical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    /// A boot image; what it carries decides where it can go.
    Boot { kernel: bool, ramdisk: Ramdisk },
    VendorBoot,
    Dtbo,
    Vbmeta,
    /// A raw or sparse super image, holding every partition of both slots.
    Super,
    /// An erofs, ext4 or f2fs filesystem for a logical partition in super.
    Logical,
}

/// The ramdisk a boot image carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ramdisk {
    None,
    /// The one that starts Android.
    Generic,
    /// A recovery's, which holds the recovery program.
    Recovery,
}

impl ImageKind {
    /// The partitions an image of this kind can go to, the likeliest first.
    /// A recovery that brings its own kernel can also be the boot image of
    /// a phone whose recovery lives in boot; without one it needs boot's.
    pub fn partitions(self) -> &'static [&'static str] {
        match self {
            ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Recovery } => &["recovery", "boot"],
            ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Recovery } => &["recovery"],
            ImageKind::Boot { kernel: true, .. } => &["boot"],
            ImageKind::Boot { kernel: false, .. } => &["init_boot"],
            ImageKind::VendorBoot => &["vendor_boot"],
            ImageKind::Dtbo => &["dtbo"],
            ImageKind::Vbmeta => &["vbmeta", "vbmeta_system", "vbmeta_vendor"],
            ImageKind::Super => &["super"],
            ImageKind::Logical => &[],
        }
    }
}

/// The image `file` holds, from `head`, its first bytes, and for a boot
/// image its ramdisk; `None` when it is no image this recovery writes.
pub fn detect<R: Read + Seek>(file: &mut R, head: &[u8]) -> Result<Option<ImageKind>> {
    if head.starts_with(BOOT_MAGIC) {
        let header = Header::parse(&mut Cursor::new(head)).context("read the boot image header")?;
        let kernel = header.kernel_size() > 0;
        let ramdisk = match header.ramdisk_size() {
            0 => Ramdisk::None,
            size => {
                file.seek(SeekFrom::Start(header.ramdisk_position() as u64)).context("seek to the ramdisk")?;
                ramdisk(file.take(u64::from(size))).context("read the ramdisk")?
            }
        };
        ensure!(kernel || ramdisk != Ramdisk::None, "the boot image holds neither a kernel nor a ramdisk");
        return Ok(Some(ImageKind::Boot { kernel, ramdisk }));
    }
    if head.starts_with(VENDOR_BOOT_MAGIC) {
        VendorHeader::read(&mut Cursor::new(head)).context("read the vendor boot image header")?;
        return Ok(Some(ImageKind::VendorBoot));
    }
    if head.starts_with(DTBO_MAGIC) {
        return Ok(Some(ImageKind::Dtbo));
    }
    if head.starts_with(VBMETA_MAGIC) {
        return Ok(Some(ImageKind::Vbmeta));
    }
    if head.starts_with(SPARSE_MAGIC) {
        let super_image = crate::sparse::expands_to(file, SUPER_GEOMETRY_AT, SUPER_GEOMETRY_MAGIC)?;
        return Ok(Some(if super_image { ImageKind::Super } else { ImageKind::Logical }));
    }
    // A filesystem for one logical partition: erofs and f2fs open their
    // superblock a kilobyte in, and ext4 keeps its magic inside that one.
    let mut superblock = [0u8; 58];
    if file.seek(SeekFrom::Start(1024)).is_ok() && file.read_exact(&mut superblock).is_ok() {
        let first = u32::from_le_bytes(superblock[..4].try_into().expect("four bytes"));
        let ext = u16::from_le_bytes(superblock[56..58].try_into().expect("two bytes")) == 0x53ef;
        if first == 0xe0e1_a2e1 || first == 0xf2f5_2010 || ext {
            return Ok(Some(ImageKind::Logical));
        }
    }
    // A super image's geometry opens past the page it keeps clear, so it is
    // past what `head` holds and is read where it is.
    file.seek(SeekFrom::Start(SUPER_GEOMETRY_AT)).context("seek to where a super image's geometry opens")?;
    let mut geometry = [0u8; 4];
    match file.read_exact(&mut geometry) {
        Ok(()) if geometry == SUPER_GEOMETRY_MAGIC => Ok(Some(ImageKind::Super)),
        Ok(()) => Ok(None),
        // Shorter than a super image's first page and the geometry after it.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e).context("read where a super image's geometry opens"),
    }
}

/// Whether a packed ramdisk is a recovery's, by the names in its archive.
fn ramdisk(packed: impl Read) -> Result<Ramdisk> {
    Ok(match holds(packed, |name| RECOVERY_PROGRAMS.contains(&name))? {
        true => Ramdisk::Recovery,
        false => Ramdisk::Generic,
    })
}

/// Whether a packed ramdisk has an entry whose name `wanted` picks.
fn holds(packed: impl Read, wanted: impl Fn(&str) -> bool) -> Result<bool> {
    Ok(find(packed, wanted, |_| Ok(()))?.is_some())
}

/// What `take` makes of the first entry of a packed ramdisk whose name
/// `wanted` picks, read from its start; none when no entry's name is
/// picked.
fn find<T>(packed: impl Read, wanted: impl Fn(&str) -> bool, take: impl FnOnce(&mut dyn Read) -> Result<T>) -> Result<Option<T>> {
    let mut packed = BufReader::new(packed);
    let start = packed.fill_buf().context("read the ramdisk's first bytes")?;
    let mut rest: Box<dyn Read + '_> = if start.starts_with(LZ4_LEGACY) || start.starts_with(LZ4_FRAME) {
        Box::new(lz4_flex::frame::FrameDecoder::new(packed))
    } else if start.starts_with(GZIP) {
        Box::new(flate2::bufread::MultiGzDecoder::new(packed))
    } else if start.starts_with(NEWC) {
        Box::new(packed)
    } else {
        bail!("a ramdisk packed in an unknown way, starting {:02x?}", &start[..start.len().min(4)]);
    };
    loop {
        let mut entry = cpio::NewcReader::new(rest).context("read a ramdisk entry")?;
        if entry.entry().is_trailer() {
            return Ok(None);
        }
        if wanted(entry.entry().name().trim_start_matches("./")) {
            return take(&mut entry).map(Some);
        }
        rest = entry.finish().context("read past a ramdisk entry")?;
    }
}

/// Whether `file` is a Skyward recovery: a boot image whose ramdisk carries
/// the device configuration Skyward is packed with, packed in one of the
/// ways read here, as Skyward packs it.
pub fn is_skyward<R: Read + Seek>(file: &mut R) -> Result<bool> {
    Ok(device_config(file)?.is_some())
}

/// The device configuration a Skyward recovery carries in its ramdisk;
/// none when `file` is no Skyward recovery.
pub fn device_config<R: Read + Seek>(file: &mut R) -> Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(4096);
    file.take(4096).read_to_end(&mut head).context("read the image's first bytes")?;
    if !head.starts_with(BOOT_MAGIC) {
        return Ok(None);
    }
    let header = Header::parse(&mut Cursor::new(&head)).context("read the boot image header")?;
    if header.ramdisk_size() == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(header.ramdisk_position() as u64)).context("seek to the ramdisk")?;
    let mut ramdisk = BufReader::new(file.take(u64::from(header.ramdisk_size())));
    let start = ramdisk.fill_buf().context("read the ramdisk's first bytes")?;
    if ![LZ4_LEGACY, LZ4_FRAME, GZIP, NEWC].iter().any(|magic| start.starts_with(magic)) {
        return Ok(None);
    }
    let read = |entry: &mut dyn Read| {
        let mut config = Vec::new();
        entry.read_to_end(&mut config).context("read the device configuration")?;
        Ok(config)
    };
    find(ramdisk, |name| name == skyward_config::ramdisk::CONFIG, read).context("read the ramdisk")
}

/// The partition `name` of `slot` among the links in `dir`.
pub fn device(dir: &Path, name: &str, slot: Slot) -> PathBuf {
    dir.join(format!("{name}{}", slot.suffix()))
}

/// The one partition a super image goes to among the links in `dir`: super
/// holds the partitions of both slots inside it, so it has no slot of its own
/// and no sibling.
pub fn super_device(dir: &Path) -> PathBuf {
    dir.join("super")
}

/// The partitions `kind` fits that this phone has, among the links in `dir`,
/// the likeliest first: a super image's is the one node that holds both
/// slots, and the others' are in both slots.
///
/// An image whose kind is known is offered the partitions it fits first, and
/// every other partition this phone keeps in both slots after them: the kind
/// is read from the image's own header, and a header is not the only thing an
/// image may hold - a boot image that is really another phone's, a vendor
/// boot packed as a boot one - so whoever is at the screen is the one who
/// knows where it goes. A super image goes to super alone: it holds both
/// slots' partitions, and writing any of them alone leaves the other stale.
pub fn partitions(kind: ImageKind, dir: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for name in kind.partitions() {
        if has_partition(kind, dir, name)? {
            found.push((*name).to_string());
        }
    }
    if kind == ImageKind::Super {
        return Ok(found);
    }
    for name in paired_partitions(dir)? {
        if !found.contains(&name) {
            found.push(name);
        }
    }
    Ok(found)
}

/// The partitions this phone keeps a node for in both slots, by name, sorted:
/// what an image may be written to beyond the one its own header names.
///
/// A node under `dir` whose name ends in `_a` and whose `_b` is there too is
/// one of them. The names a bootloader and the phone's own table use are
/// kept out - the slot suffixes themselves, `super`, which has no slot, and
/// the `by-name` links that name no partition - since writing them from a
/// stray image is not something a screen should offer.
fn paired_partitions(dir: &Path) -> Result<Vec<String>> {
    const NOT_A_PARTITION: [&str; 4] = ["super", "userdata", "metadata", "misc"];
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name.strip_suffix("_a") else { continue };
        if stem.is_empty() || NOT_A_PARTITION.contains(&stem) {
            continue;
        }
        if dir.join(format!("{stem}_b")).try_exists().unwrap_or(false) {
            names.push(stem.to_string());
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Whether this phone has the partition `name` an image of `kind` fits, among
/// the links in `dir`.
fn has_partition(kind: ImageKind, dir: &Path, name: &str) -> Result<bool> {
    if kind == ImageKind::Super {
        let path = super_device(dir);
        return path.try_exists().with_context(|| format!("look for {}", path.display()));
    }
    let mut has = true;
    for slot in [Slot::A, Slot::B] {
        let path = device(dir, name, slot);
        has &= path.try_exists().with_context(|| format!("look for {}", path.display()))?;
    }
    Ok(has)
}

/// Write `len` bytes of `image` to all of `devices` in one pass, discarding
/// each partition's range first, then read each back and compare: the whole
/// of a short image, and a window at the start, the middle, and the end of a
/// long one. A signed image smaller than its partition gets its footer moved
/// to the partition's end, with zeros between, as fastboot does. `progress`
/// hears the bytes written and read back so far, of all.
/// How many writers to keep the device busy with: one per core there is, kept
/// within reason, since more than a handful only queue up on one device.
fn writers() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8)
}

pub fn flash<R: Read + Seek + Send>(image: &mut R, len: u64, devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    flash_as(image, len, devices, Purpose::Partition, progress)
}

/// Write a filesystem image into the logical partitions `devices` are mapped
/// as, each of which must hold all of it. See [`Purpose`].
pub fn flash_logical<R: Read + Seek + Send>(image: &mut R, len: u64, devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    flash_as(image, len, devices, Purpose::Logical, progress)
}

fn flash_as<R: Read + Seek + Send>(
    image: &mut R,
    len: u64,
    devices: &[PathBuf],
    purpose: Purpose,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    ensure!(!devices.is_empty(), "no partition to write");
    let mut outs = Vec::with_capacity(devices.len());
    for path in devices {
        let mut f = OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("open {}", path.display()))?;
        let size = f.seek(SeekFrom::End(0)).with_context(|| format!("find the size of {}", path.display()))?;
        f.seek(SeekFrom::Start(0)).with_context(|| format!("rewind {}", path.display()))?;
        outs.push((path, f, size));
    }
    // A logical partition is written through a mapping this recovery made for
    // the write alone. Its image is a filesystem, not a partition: no AVB
    // footer is moved in it, and the device must not be discarded, since a
    // sparse image leaves untouched everything its chunks do not reach.
    let logical = purpose == Purpose::Logical;
    // A partition written into both slots is the same one mirrored, so the two
    // agree on its size. A logical partition need not: one slot may have been
    // grown, or an update may have resized one of them, so each is asked for
    // the room it actually has rather than all for the first one's.
    let size = outs.iter().map(|(_, _, size)| *size).min().unwrap_or(0);
    if !logical {
        ensure!(outs.iter().all(|(_, _, s)| *s == size), "the partition differs in size between slots");
    }
    if let Some(expanded) = crate::sparse::expanded_size(image, len).context("check the sparse image")? {
        ensure!(expanded <= size, "the sparse image expands to {expanded} bytes, more than the {size} its partition holds");
        // Both slots are one write as far as the page is concerned: the count
        // goes on where the last slot left it, rather than starting again.
        let slots = outs.len() as u64;
        for (index, (path, f, _)) in outs.iter_mut().enumerate() {
            let base = index as u64 * expanded;
            let mut meant = |done: u64, _of: u64| progress(base + done, expanded * slots);
            // Several writers at once, each taking the part of the image it
            // was given by offset: the order the parts go down does not
            // matter, and keeping the disk's queue full is the whole point.
            crate::sparse::flash_into_file(image, len, f, writers(), &mut meant)?;
            f.sync_all().with_context(|| format!("flush {}", path.display()))?;
        }
        return Ok(());
    }
    ensure!(len <= size, "the image is {len} bytes, more than the {size} its partition holds");

    let mut footer = [0u8; FOOTER_LEN as usize];
    let moved = !logical && len >= FOOTER_LEN && len < size && {
        image.seek(SeekFrom::Start(len - FOOTER_LEN)).context("seek to the image's end")?;
        image.read_exact(&mut footer).context("read the image's end")?;
        footer.starts_with(FOOTER_MAGIC)
    };
    image.seek(SeekFrom::Start(0)).context("rewind the image")?;
    let (gap, tail): (u64, &[u8]) = if moved { (size - len - FOOTER_LEN, &footer) } else { (0, &[]) };
    let end = len + gap + tail.len() as u64;

    // Every byte of this range is about to be written over, so what the
    // storage held there is of no use: discarding it first tells the storage
    // that those blocks need not be copied away before they are written, as
    // TWRP does before it writes a partition. A phone whose storage or kernel
    // offers no discard is flashed all the same — this is a hint, and a
    // diagnostic may never be able to fail the feature it describes — so the
    // failure is only told, once, of the first partition it failed on.
    let mut undiscarded: Option<(&Path, anyhow::Error)> = None;
    for (path, ..) in &outs {
        if let Err(e) = skyward_block::erase::discard_range(path, 0, end) {
            undiscarded.get_or_insert((path.as_path(), e));
        }
    }
    if let Some((path, e)) = undiscarded {
        let _ = kmsg(&format!("{}: written without a discard first: {e:#}", path.display()));
    }

    // What is read back once written: the whole of a short image, and three
    // windows of a long one, each hashed as it is written out.
    let whole = end <= VERIFY_MOST;
    let spans = spans(end, whole, WINDOW);
    let mut parts: Vec<(u64, u64, Sha256)> = spans.iter().map(|&(at, len)| (at, len, Sha256::new())).collect();
    let read_back = spans.iter().map(|(_, len)| *len).sum::<u64>() * outs.len() as u64;
    let total = end * outs.len() as u64 + read_back;
    let name = outs.first().and_then(|(path, ..)| path.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let mut source = image.take(len).chain(io::repeat(0).take(gap)).chain(tail);

    let mut buf = vec![0u8; CHUNK];
    let mut done = 0;
    let mut at = 0;
    let started = Instant::now();
    let mut told = 0;
    while at < end {
        let n = (end - at).min(CHUNK as u64) as usize;
        source.read_exact(&mut buf[..n]).context("read the image")?;
        hash_at(&mut parts, at, &buf[..n]);
        for (path, f, _) in &mut outs {
            f.write_all(&buf[..n]).with_context(|| format!("write {}", path.display()))?;
            done += n as u64;
            progress(done, total);
        }
        at += n as u64;
        // How fast the write goes, once per GiB, so that the owner can tell
        // from the phone's own log how long a super image took and at what
        // rate; nothing here may fail the write.
        if at / RATE_EVERY > told {
            told = at / RATE_EVERY;
            let secs = started.elapsed().as_secs_f64();
            let rate = if secs > 0.0 { (at as f64 / 1e6 / secs) as u64 } else { 0 };
            let _ = kmsg(&format!("{name}: {} of {} MiB, {rate} MB/s", at >> 20, end >> 20));
        }
    }
    let digests: Vec<(u64, u64, Vec<u8>)> = parts.into_iter().map(|(at, len, hasher)| (at, len, hasher.finalize().to_vec())).collect();
    for (path, f, _) in &mut outs {
        f.sync_all().with_context(|| format!("flush {}", path.display()))?;
        drop_cache(f).with_context(|| format!("drop the cached pages of {}", path.display()))?;
    }
    for (path, f, _) in &mut outs {
        verify(f, path, &digests, &mut buf, &mut done, total, &mut *progress)?;
    }
    Ok(())
}

/// The parts of an image `end` bytes long that are read back once it is
/// written: the whole of it where `whole`, and otherwise a `window` at its
/// start, one at its middle, and one at its end. No window reaches past the
/// image's end, and an image too short to hold three of them is read whole.
fn spans(end: u64, whole: bool, window: u64) -> Vec<(u64, u64)> {
    // An image exactly three windows long holds three that meet end to end,
    // so it is not too short to be read that way.
    if whole || end < window.saturating_mul(3) {
        return vec![(0, end)];
    }
    vec![(0, window), (end / 2 - window / 2, window), (end - window, window)]
}

/// Feed `bytes`, the image's bytes from `at` on, to the hash of every part
/// they touch: the parts are hashed as the image is written, so that what a
/// window is compared against is what went to the storage, without the image
/// being kept.
fn hash_at(parts: &mut [(u64, u64, Sha256)], at: u64, bytes: &[u8]) {
    let end = at + bytes.len() as u64;
    for (part_at, part_len, hasher) in parts {
        let (from, to) = ((*part_at).max(at), (*part_at + *part_len).min(end));
        if from < to {
            if let Some(touched) = bytes.get((from - at) as usize..(to - at) as usize) {
                hasher.update(touched);
            }
        }
    }
}

/// Read each part of what was written back from `f` and compare it with what
/// those bytes hashed to as they were written; `what` names the partition in
/// the errors. `done` and `total` are the progress of the whole flash, and
/// `buf` is the buffer the write used, reused here.
fn verify(f: &mut File, what: &Path, parts: &[(u64, u64, Vec<u8>)], buf: &mut [u8], done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    ensure!(!buf.is_empty(), "a buffer to read back into");
    for (at, len, want) in parts {
        f.seek(SeekFrom::Start(*at)).with_context(|| format!("seek to {at} of {}", what.display()))?;
        let mut back = Sha256::new();
        let mut left = *len;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n]).with_context(|| format!("read back {}", what.display()))?;
            back.update(&buf[..n]);
            left -= n as u64;
            *done += n as u64;
            progress(*done, total);
        }
        ensure!(back.finalize().to_vec() == *want, "{} reads back different from what was written", what.display());
    }
    Ok(())
}

pub(crate) use skyward_block::drop_cache;

/// Images made up for the tests here and in the modules that look into
/// partitions.
#[cfg(test)]
pub(crate) mod samples {
    use super::*;
    use abootimg_oxide::{HeaderV3, OsVersionPatch};

    /// A version 4 boot image with a kernel of `kernel` bytes and `ramdisk`
    /// as its ramdisk, each padded to the page.
    pub fn boot_image(kernel: u32, ramdisk: &[u8]) -> Vec<u8> {
        let header = Header::V3(HeaderV3 {
            kernel_size: kernel,
            ramdisk_size: ramdisk.len() as u32,
            osversionpatch: OsVersionPatch(0),
            cmdline: Box::new([0; 1536]),
            v4_signature_size: Some(0),
        });
        let mut out = Vec::new();
        header.write(&mut out).unwrap();
        out.resize(4096, 0);
        out.resize(4096 + (kernel as usize).div_ceil(4096) * 4096, 0x4b);
        out.extend_from_slice(ramdisk);
        out.resize(out.len().div_ceil(4096) * 4096, 0);
        out
    }

    /// A raw super image as `lpmake` builds one: a page kept clear, then the
    /// geometry the metadata follows, whose size is the next field.
    pub fn super_image() -> Vec<u8> {
        let mut out = vec![0u8; SUPER_GEOMETRY_AT as usize];
        out.extend_from_slice(&SUPER_GEOMETRY_MAGIC);
        out.extend_from_slice(&0x28u32.to_le_bytes());
        out.resize(1 << 20, 0);
        out
    }

    /// A newc archive of empty files named `names`.
    pub fn archive(names: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for name in names {
            out = cpio::NewcBuilder::new(name).mode(0o100644).write(out, 0).finish().unwrap();
        }
        cpio::newc::trailer(out).unwrap()
    }

    pub use skyward_bootimg::lz4_legacy;

    /// A recovery image, Skyward's or the stock one it is packed on.
    pub fn recovery(skyward: bool) -> Vec<u8> {
        let mut names = vec!["init", "system/bin/recovery", "prop.default"];
        if skyward {
            names.extend(["skyward", "skyward/device.toml", "skyward/MiSansVF.ttf"]);
        }
        boot_image(0, &lz4_legacy(&archive(&names)))
    }

    /// Skyward's recovery for the phone `codename` names, its device
    /// configuration naming it.
    pub fn skyward_for(codename: &str) -> Vec<u8> {
        let config = format!("[device]\ncodename = \"{codename}\"\n");
        let mut out = Vec::new();
        for (name, data) in [("init", &b""[..]), ("system/bin/recovery", b""), ("skyward/device.toml", config.as_bytes())] {
            let mut entry = cpio::NewcBuilder::new(name).mode(0o100644).write(out, data.len() as u32);
            entry.write_all(data).unwrap();
            out = entry.finish().unwrap();
        }
        boot_image(0, &lz4_legacy(&cpio::newc::trailer(out).unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::samples::{archive, boot_image, lz4_legacy, recovery, skyward_for, super_image};
    use super::*;
    use abootimg_oxide::binrw::BinWrite;
    use abootimg_oxide::VendorHeaderV4;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    fn kind_of(image: &[u8]) -> Result<Option<ImageKind>> {
        detect(&mut Cursor::new(image), &image[..image.len().min(4096)])
    }

    #[test]
    fn boot_images_go_where_what_they_carry_fits() {
        let recovery = archive(&["init", "system", "system/bin", "system/bin/recovery", "sbin"]);
        let generic = archive(&["init", "first_stage_ramdisk", "system/bin/snapuserd"]);

        let kind = kind_of(&boot_image(0, &lz4_legacy(&recovery))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Recovery });
        assert_eq!(kind.partitions(), ["recovery"]);
        let kind = kind_of(&boot_image(0, &gzip(&generic))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: false, ramdisk: Ramdisk::Generic });
        assert_eq!(kind.partitions(), ["init_boot"]);
        let kind = kind_of(&boot_image(5000, &recovery)).unwrap().unwrap();
        assert_eq!(kind.partitions(), ["recovery", "boot"]);
        let kind = kind_of(&boot_image(5000, &lz4_legacy(&generic))).unwrap().unwrap();
        assert_eq!(kind, ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Generic });
        assert_eq!(kind.partitions(), ["boot"]);
        assert_eq!(kind_of(&boot_image(5000, &[])).unwrap(), Some(ImageKind::Boot { kernel: true, ramdisk: Ramdisk::None }));

        assert!(kind_of(&boot_image(0, &[])).is_err());
        assert!(kind_of(&boot_image(0, b"BZh91AY&SY")).is_err(), "a ramdisk packed some other way");
        assert!(kind_of(b"ANDROID!").is_err());
    }

    #[test]
    fn skyward_is_told_from_the_stock_recovery_it_is_packed_on() {
        assert!(is_skyward(&mut Cursor::new(recovery(true))).unwrap());
        assert!(!is_skyward(&mut Cursor::new(recovery(false))).unwrap());
        assert!(!is_skyward(&mut Cursor::new(boot_image(5000, &[]))).unwrap(), "a boot image with no ramdisk");
        assert!(!is_skyward(&mut Cursor::new(boot_image(0, b"\xfd7zXZ\0"))).unwrap(), "a ramdisk packed as Skyward never packs it");
        assert!(!is_skyward(&mut Cursor::new(vec![0u8; 8192])).unwrap(), "an erased partition");
    }

    #[test]
    fn skyward_carries_its_device_configuration() {
        let config = device_config(&mut Cursor::new(skyward_for("ishtar"))).unwrap().expect("Skyward carries one");
        assert_eq!(config, b"[device]\ncodename = \"ishtar\"\n");
        assert!(is_skyward(&mut Cursor::new(skyward_for("ishtar"))).unwrap());
        assert_eq!(device_config(&mut Cursor::new(recovery(false))).unwrap(), None);
    }

    #[test]
    fn other_images_are_told_by_their_magic() {
        let vendor = VendorHeader {
            page_size: 4096,
            kernel_addr: 0,
            ramdisk_addr: 0,
            vendor_ramdisk_size: 0,
            cmdline: Box::new([0; 2048]),
            tags_addr: 0,
            board_name: [0; 16],
            dtb_size: 0,
            dtb_addr: 0,
            v4: Some(VendorHeaderV4 {
                vendor_ramdisk_table_size: 0,
                vendor_ramdisk_table_entry_num: 0,
                vendor_ramdisk_table_entry_size: 0,
                bootconfig_size: 0,
            }),
        };
        let mut bytes = Cursor::new(Vec::new());
        vendor.write(&mut bytes).unwrap();
        assert_eq!(kind_of(bytes.get_ref()).unwrap(), Some(ImageKind::VendorBoot));
        assert_eq!(kind_of(&[0xd7, 0xb7, 0xab, 0x1e, 0, 0, 0, 0x40]).unwrap(), Some(ImageKind::Dtbo));
        assert_eq!(kind_of(b"AVB0\0\0\0\x01").unwrap(), Some(ImageKind::Vbmeta));
        assert!(kind_of(b"\x3a\xff\x26\xed sparse").is_err());
    }

    #[test]
    fn a_super_image_is_told_by_the_geometry_past_its_first_page() {
        let kind = kind_of(&super_image()).unwrap().expect("a super image");
        assert_eq!(kind, ImageKind::Super);
        assert_eq!(kind.partitions(), ["super"]);
        assert_eq!(kind_of(&vec![0u8; 1 << 16]).unwrap(), None, "an erased partition");
        assert_eq!(kind_of(&vec![0u8; SUPER_GEOMETRY_AT as usize + 2]).unwrap(), None, "too short to hold the geometry");
        let mut moved = vec![0u8; 1 << 16];
        moved[..4].copy_from_slice(&SUPER_GEOMETRY_MAGIC);
        assert_eq!(kind_of(&moved).unwrap(), None, "the geometry where a super image keeps its first page clear");
        // A sparse image is told from its chunks: one whose layout opens with
        // super's geometry is super, and anything else is a filesystem for one
        // logical partition.
        let mut sparse = vec![0u8; 1 << 16];
        sparse[..4].copy_from_slice(SPARSE_MAGIC);
        let at = SUPER_GEOMETRY_AT as usize;
        sparse[at..at + 4].copy_from_slice(&SUPER_GEOMETRY_MAGIC);
        assert!(kind_of(&sparse).is_err(), "a sparse image with no valid header is refused, not guessed at");
    }

    #[test]
    fn a_super_image_goes_to_the_one_partition_that_holds_both_slots() {
        let dir = tempfile::tempdir().unwrap();
        assert!(partitions(ImageKind::Super, dir.path()).unwrap().is_empty(), "a phone with no super");
        for name in ["super", "super_a", "super_b"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        assert_eq!(partitions(ImageKind::Super, dir.path()).unwrap(), ["super"]);
        assert_eq!(super_device(dir.path()), dir.path().join("super"));
    }

    #[test]
    fn only_partitions_the_phone_has_in_both_slots_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["boot_a", "boot_b", "recovery_a", "recovery_b", "init_boot_a", "init_boot_b", "vbmeta_a", "vbmeta_b", "vbmeta_system_a", "super", "userdata_a", "misc_a"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        // What the image's own header names comes first; every other partition
        // the phone keeps in both slots follows, since a header is not the
        // only thing an image may hold and whoever is at the screen knows
        // where one goes. A node without both slots is not offered -
        // vbmeta_system is here with one slot only - and neither is one whose
        // name is the bootloader's or the phone's own.
        let both = ImageKind::Boot { kernel: true, ramdisk: Ramdisk::Recovery };
        assert_eq!(
            partitions(both, dir.path()).unwrap(),
            ["recovery", "boot", "init_boot", "vbmeta"]
        );
        assert_eq!(
            partitions(ImageKind::Vbmeta, dir.path()).unwrap(),
            ["vbmeta", "boot", "init_boot", "recovery"]
        );
        assert_eq!(
            partitions(ImageKind::Dtbo, dir.path()).unwrap(),
            ["boot", "init_boot", "recovery", "vbmeta"]
        );
    }

    #[test]
    fn a_super_image_goes_to_super_alone() {
        // It holds the partitions of both slots, so writing any of them on its
        // own leaves the other stale: it is not offered as a choice.
        let dir = tempfile::tempdir().unwrap();
        for name in ["super", "boot_a", "boot_b"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        assert_eq!(partitions(ImageKind::Super, dir.path()).unwrap(), ["super"]);
    }

    /// A partition of `size` bytes filled with 0xAA, so untouched bytes
    /// show.
    fn partition(dir: &Path, name: &str, size: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![0xaa; size]).unwrap();
        path
    }

    fn flash_all(image: &[u8], devices: &[PathBuf]) -> Result<Vec<(u64, u64)>> {
        let mut seen = Vec::new();
        flash(&mut Cursor::new(image), image.len() as u64, devices, &mut |done, total| seen.push((done, total)))?;
        Ok(seen)
    }

    fn flash_into_logical(image: &[u8], devices: &[PathBuf]) -> Result<()> {
        flash_logical(&mut Cursor::new(image), image.len() as u64, devices, &mut |_, _| {})
    }

    #[test]
    fn a_logical_partition_may_hold_another_amount_in_each_slot() {
        // One slot grown, or an update that resized one of them, leaves the
        // two slots' partitions of the same name different lengths.
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 3 << 20), partition(dir.path(), "system_b", 2 << 20)];
        let image = vec![0x5Au8; 1 << 20];
        flash_into_logical(&image, &slots).unwrap();
        for path in &slots {
            let got = std::fs::read(path).unwrap();
            assert_eq!(&got[..image.len()], &image[..], "{} holds the image", path.display());
            assert!(
                got[image.len()..].iter().all(|&b| b == 0xaa),
                "and nothing past it, {}",
                path.display()
            );
        }
    }

    /// A sparse image of `data`, one raw chunk, as `img2simg` lays one.
    fn sparse_of(data: &[u8]) -> Vec<u8> {
        let block = 4096u32;
        let blocks = (data.len() / block as usize) as u32;
        let mut out = Vec::new();
        out.extend([0x3a, 0xff, 0x26, 0xed]);
        for n in [1u16, 0, 28, 12] {
            out.extend(n.to_le_bytes());
        }
        for n in [block, blocks, 1u32, 0] {
            out.extend(n.to_le_bytes());
        }
        out.extend(0xcac1u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(blocks.to_le_bytes());
        out.extend((12 + data.len() as u32).to_le_bytes());
        out.extend(data);
        out
    }

    #[test]
    fn a_sparse_filesystem_image_goes_into_logical_partitions_of_any_size() {
        let dir = tempfile::tempdir().unwrap();
        let small = partition(dir.path(), "system_a", 1 << 20);
        let big = partition(dir.path(), "system_b", 2 << 20);
        let data: Vec<u8> = (0..12 * 1024).map(|i| (i % 251) as u8).collect();
        flash_into_logical(&sparse_of(&data), &[small.clone(), big.clone()]).unwrap();
        for path in [&small, &big] {
            let got = std::fs::read(path).unwrap();
            assert_eq!(&got[..data.len()], &data[..], "{} holds the expansion", path.display());
            assert!(got[data.len()..].iter().all(|&b| b == 0xaa), "and nothing past it, {}", path.display());
        }
    }

    #[test]
    fn a_sparse_image_that_does_not_fit_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let small = partition(dir.path(), "system_a", 8 << 10);
        let data = vec![0x11u8; 12 * 1024];
        let err = flash_into_logical(&sparse_of(&data), std::slice::from_ref(&small)).unwrap_err();
        assert!(err.to_string().contains("expands to"), "{err}");
        assert!(std::fs::read(&small).unwrap().iter().all(|&b| b == 0xaa), "the partition is as it was");
    }

    #[test]
    fn a_logical_image_that_ends_like_a_signed_one_keeps_its_end_where_it_is() {
        // A filesystem's last bytes are nobody's footer: moving them to the
        // partition's end, as a signed partition image's footer is moved,
        // would corrupt it.
        let dir = tempfile::tempdir().unwrap();
        let path = partition(dir.path(), "system_a", 3 << 20);
        let mut image = vec![0x77u8; 4096 - 64];
        image.extend_from_slice(b"AVBf");
        image.resize(4096, 0);
        flash_into_logical(&image, std::slice::from_ref(&path)).unwrap();
        let got = std::fs::read(&path).unwrap();
        assert_eq!(&got[..4096], &image[..], "the image is where it was written");
        assert!(got[4096..].iter().all(|&b| b == 0xaa), "and its end was not moved to the partition's");
    }

    #[test]
    fn the_count_of_a_plain_image_ends_at_what_both_slots_and_their_read_back_take() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "boot_a", 3 << 20), partition(dir.path(), "boot_b", 3 << 20)];
        let image = vec![0x44u8; 1 << 20];
        let mut seen: Vec<(u64, u64)> = Vec::new();
        flash(&mut Cursor::new(&image), image.len() as u64, &slots, &mut |done, of| seen.push((done, of))).unwrap();
        let last = seen.last().copied().expect("the count was reported");
        assert_eq!(last.0, last.1, "it ends where it said it would");
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 == w[1].1), "forward, against one total: {seen:?}");
        let image_len = image.len() as u64;
        assert_eq!(last.1, image_len * 4, "written and read back, in both slots");
    }

    #[test]
    fn a_sparse_image_written_into_both_slots_counts_to_the_end_of_the_second() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "system_a", 1 << 20), partition(dir.path(), "system_b", 1 << 20)];
        let data = vec![0x33u8; 12 * 1024];
        let image = sparse_of(&data);
        let mut seen: Vec<(u64, u64)> = Vec::new();
        flash_logical(&mut Cursor::new(&image), image.len() as u64, &slots, &mut |done, of| seen.push((done, of))).unwrap();
        let expanded = data.len() as u64;
        assert!(!seen.is_empty(), "the count is reported at all");
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "the second slot goes on from the first: {seen:?}");
        assert!(seen.iter().all(|(_, of)| *of == 2 * expanded), "against what both slots take: {seen:?}");
        assert_eq!(seen.last().copied(), Some((2 * expanded, 2 * expanded)), "and it ends when the second is written");
    }

    #[test]
    fn a_partition_written_into_both_slots_is_the_same_size_in_them() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "boot_a", 8192), partition(dir.path(), "boot_b", 4096)];
        let err = flash_all(&[1u8; 4096], &slots).unwrap_err();
        assert!(err.to_string().contains("differs in size"), "{err}");
    }

    #[test]
    fn an_unsigned_image_leaves_the_rest_of_the_partition_alone() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 3 << 20), partition(dir.path(), "dtbo_b", 3 << 20)];
        let image: Vec<u8> = (0..(1 << 20) + 300).map(|i| (i % 251) as u8).collect();
        let seen = flash_all(&image, &slots).unwrap();
        for slot in &slots {
            let got = std::fs::read(slot).unwrap();
            assert_eq!(&got[..image.len()], &image[..]);
            assert!(got[image.len()..].iter().all(|&b| b == 0xaa));
        }
        let total = image.len() as u64 * 4;
        assert_eq!(seen.last(), Some(&(total, total)));
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn a_signed_image_has_its_footer_moved_to_the_partition_end() {
        let dir = tempfile::tempdir().unwrap();
        let size = 2 << 20;
        let slots = [partition(dir.path(), "boot_a", size)];
        let mut image = vec![0x11u8; 100_000];
        let mut footer = b"AVBf".to_vec();
        footer.resize(FOOTER_LEN as usize, 0x22);
        image.extend_from_slice(&footer);
        flash_all(&image, &slots).unwrap();
        let got = std::fs::read(&slots[0]).unwrap();
        assert_eq!(&got[..image.len()], &image[..]);
        assert!(got[image.len()..size - 64].iter().all(|&b| b == 0));
        assert_eq!(&got[size - 64..], &footer[..]);
    }

    #[test]
    fn an_image_the_size_of_its_partition_is_written_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "vbmeta_a", 8192)];
        let mut image = vec![0x33u8; 8192 - 64];
        image.extend_from_slice(b"AVBf");
        image.resize(8192, 0x44);
        flash_all(&image, &slots).unwrap();
        assert_eq!(std::fs::read(&slots[0]).unwrap(), image);
    }

    #[test]
    fn an_image_larger_than_its_partition_is_refused_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let slots = [partition(dir.path(), "dtbo_a", 4096)];
        let err = flash_all(&[1u8; 4097], &slots).unwrap_err();
        assert!(err.to_string().contains("4097"), "{err}");
        assert!(std::fs::read(&slots[0]).unwrap().iter().all(|&b| b == 0xaa));
    }

    /// What `bytes` hash to, as a part of a written image is compared.
    fn digest_of(bytes: &[u8]) -> Vec<u8> {
        Sha256::digest(bytes).to_vec()
    }

    #[test]
    fn a_long_image_is_read_back_as_three_windows_and_a_short_one_whole() {
        assert_eq!(spans(3 << 20, false, WINDOW), [(0, WINDOW), ((3 << 20) / 2 - WINDOW / 2, WINDOW), ((3 << 20) - WINDOW, WINDOW)], "a window at each end and the middle");
        assert_eq!(spans(9 << 30, true, WINDOW), [(0, 9 << 30)], "a whole read-back is one part");
        assert_eq!(spans(20, false, 8), [(0, 20)], "too short to hold three windows");
        assert_eq!(spans(0, false, 8), [(0, 0)], "an empty image");
    }

    #[test]
    fn the_windows_of_an_image_are_hashed_as_it_is_written() {
        let data: Vec<u8> = (0..100u32).map(|i| (i * 7) as u8).collect();
        let spans = spans(data.len() as u64, false, 8);
        let mut parts: Vec<(u64, u64, Sha256)> = spans.iter().map(|&(at, len)| (at, len, Sha256::new())).collect();
        let mut at = 0;
        for chunk in data.chunks(7) {
            hash_at(&mut parts, at, chunk);
            at += chunk.len() as u64;
        }
        assert_eq!(at as usize, data.len(), "the whole image was fed in");
        for ((at, len, hasher), (want_at, want_len)) in parts.into_iter().zip(spans) {
            assert_eq!((at, len), (want_at, want_len));
            let want = digest_of(data.get(at as usize..(at + len) as usize).unwrap_or_default());
            assert_eq!(hasher.finalize().to_vec(), want, "the window at {at}");
        }
    }

    #[test]
    fn a_read_back_that_differs_from_what_was_written_fails_the_flash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("super");
        let data: Vec<u8> = (0..64u32).map(|i| (i * 5) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let parts = |data: &[u8]| -> Vec<(u64, u64, Vec<u8>)> {
            spans(data.len() as u64, false, 8).into_iter().map(|(at, len)| (at, len, digest_of(&data[at as usize..(at + len) as usize]))).collect()
        };
        let total = parts(&data).iter().map(|(_, len, _)| *len).sum::<u64>();
        let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut buf = vec![0u8; 16];
        let mut done = 0;
        verify(&mut f, &path, &parts(&data), &mut buf, &mut done, total, &mut |_, _| {}).unwrap();
        assert_eq!(done, total, "only the windows were read");

        // A byte under no window is never read back, so what changed there is
        // not noticed; a byte under a window is compared and fails the write.
        f.seek(SeekFrom::Start(20)).unwrap();
        f.write_all(&[0xff]).unwrap();
        verify(&mut f, &path, &parts(&data), &mut buf, &mut 0u64, total, &mut |_, _| {}).unwrap();
        f.seek(SeekFrom::Start(30)).unwrap();
        f.write_all(&[0xee]).unwrap();
        let err = verify(&mut f, &path, &parts(&data), &mut buf, &mut 0u64, total, &mut |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("different from what was written"), "{err}");
    }
}
