// SPDX-License-Identifier: GPL-2.0-only
use super::*;
use alloc::string::String;
use alloc::vec::Vec;

const MIB: u64 = 2048;

fn esp_disk() -> (Memory, gpt::Partition) {
    let mut d = Memory::new(80 * MIB);
    let esp = gpt::Partition {
        kind: gpt::ESP,
        id: gpt::Guid::new(1, 2, 3, [4; 8]),
        first: 2048,
        last: 2048 + 64 * MIB - 1,
        name: String::from("EFI system"),
    };
    let data = gpt::Partition {
        kind: gpt::JAKOFS,
        id: gpt::Guid::new(5, 6, 7, [8; 8]),
        first: esp.last + 1,
        last: gpt::last_usable(80 * MIB),
        name: String::from("Jako data"),
    };
    gpt::write(
        &mut d,
        gpt::Guid::new(9, 9, 9, [9; 8]),
        &[esp.clone(), data],
    )
    .unwrap();
    (d, esp)
}

#[test]
fn crc32_matches_the_standard_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn gpt_round_trips_and_survives_a_damaged_primary() {
    let (mut d, esp) = esp_disk();
    let parts = gpt::read(&mut d).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(gpt::find(&parts, gpt::ESP), Some(&esp));
    assert_eq!(gpt::find(&parts, gpt::JAKOFS).unwrap().name, "Jako data");
    // The protective MBR.
    assert_eq!(&d.0[510..512], &[0x55, 0xAA]);
    assert_eq!(d.0[446 + 4], 0xEE);
    // Damage the primary header: the backup is used.
    d.0[512 + 40] ^= 0xFF;
    assert_eq!(gpt::read(&mut d).unwrap().len(), 2);
}

#[test]
fn gpt_refuses_overlaps() {
    let mut d = Memory::new(8 * MIB);
    let p = |first, last| gpt::Partition {
        kind: gpt::ESP,
        id: gpt::Guid::default(),
        first,
        last,
        name: String::new(),
    };
    assert_eq!(
        gpt::write(
            &mut d,
            gpt::Guid::default(),
            &[p(2048, 4000), p(3000, 5000)]
        ),
        Err(Error::Invalid)
    );
    assert_eq!(
        gpt::write(&mut d, gpt::Guid::default(), &[p(10, 4000)]),
        Err(Error::Invalid)
    );
}

fn with_fat<R>(f: impl FnOnce(&mut fat::Fat<'_, Part<'_, Memory>>) -> R) -> (Memory, R) {
    let (mut d, esp) = esp_disk();
    {
        let mut p = Part::new(&mut d, esp.first, esp.sectors()).unwrap();
        fat::format(&mut p, "JAKO", 0x1234_5678, esp.first as u32).unwrap();
    }
    let r = {
        let mut p = Part::new(&mut d, esp.first, esp.sectors()).unwrap();
        let mut fs = fat::Fat::mount(&mut p).unwrap();
        f(&mut fs)
    };
    (d, r)
}

#[test]
fn files_with_long_names_round_trip() {
    with_fat(|fs| {
        fs.mkdir_all("/boot/limine").unwrap();
        fs.mkdir_all("/EFI/BOOT").unwrap();
        let big: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
        fs.write_file("/boot/limine/limine-bios.sys", &big).unwrap();
        fs.write_file("/EFI/BOOT/BOOTX64.EFI", b"efi").unwrap();
        fs.write_file("/boot/limine/limine.conf", b"timeout: 3\n")
            .unwrap();
        assert_eq!(fs.read_file("/boot/limine/limine-bios.sys").unwrap(), big);
        assert_eq!(
            fs.read_file("/efi/boot/bootx64.efi").unwrap(),
            b"efi",
            "case-insensitive"
        );
        let names: Vec<String> = fs
            .list("/boot/limine")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["limine-bios.sys", "limine.conf"]);
        let root: Vec<(String, bool)> = fs
            .list("/")
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.dir))
            .collect();
        assert_eq!(
            root,
            [(String::from("boot"), true), (String::from("EFI"), true)]
        );
    });
}

#[test]
fn many_similar_long_names_get_distinct_short_names() {
    with_fat(|fs| {
        fs.mkdir("/jako").unwrap();
        for i in 0..40 {
            fs.write_file(&alloc::format!("/jako/generation-{i}.tar"), &[i as u8])
                .unwrap();
        }
        for i in 0..40 {
            assert_eq!(
                fs.read_file(&alloc::format!("/jako/generation-{i}.tar"))
                    .unwrap(),
                [i as u8]
            );
        }
        assert_eq!(fs.list("/jako").unwrap().len(), 40);
    });
}

#[test]
fn replacing_and_removing_free_their_clusters() {
    with_fat(|fs| {
        let data = alloc::vec![7u8; 100_000];
        fs.write_file("/a.bin", &data).unwrap();
        fs.write_file("/a.bin", b"small").unwrap();
        assert_eq!(fs.read_file("/a.bin").unwrap(), b"small");
        fs.remove("/a.bin").unwrap();
        assert_eq!(fs.read_file("/a.bin"), Err(Error::NotFound));
        fs.mkdir("/d").unwrap();
        fs.write_file("/d/x", b"1").unwrap();
        assert_eq!(fs.remove("/d"), Err(Error::NotEmpty));
        fs.remove("/d/x").unwrap();
        fs.remove("/d").unwrap();
        assert!(!fs.exists("/d"));
        // Everything freed is usable again: fill most of the volume twice.
        let chunk = alloc::vec![1u8; 20 * 1024 * 1024];
        fs.write_file("/fill", &chunk).unwrap();
        fs.remove("/fill").unwrap();
        fs.write_file("/fill", &chunk).unwrap();
    });
}

#[test]
fn overwrite_changes_bytes_in_place_only() {
    let (mut d, ()) = with_fat(|fs| {
        let mut conf = alloc::vec![b' '; 4096];
        conf[..15].copy_from_slice(b"default_entry:1");
        fs.write_file("/limine.conf", &conf).unwrap();
    });
    let (_, esp) = esp_disk();
    let before = d.clone();
    let mut p = Part::new(&mut d, esp.first, esp.sectors()).unwrap();
    let mut fs = fat::Fat::mount(&mut p).unwrap();
    fs.overwrite("/limine.conf", 14, b"2").unwrap();
    assert_eq!(
        &fs.read_file("/limine.conf").unwrap()[..15],
        b"default_entry:2"
    );
    assert_eq!(
        fs.overwrite("/limine.conf", 4095, b"xy"),
        Err(Error::Invalid)
    );
    drop(fs);
    // Exactly one sector changed on the disk.
    let changed = before
        .0
        .chunks(SECTOR)
        .zip(d.0.chunks(SECTOR))
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(changed, 1);
}

#[test]
fn bad_names_and_small_volumes_are_refused() {
    with_fat(|fs| {
        assert_eq!(fs.write_file("/a:b", b""), Err(Error::Invalid));
        assert_eq!(fs.write_file("/no/such/dir/x", b""), Err(Error::NotFound));
        fs.write_file("/f", b"").unwrap();
        assert_eq!(fs.read_file("/f").unwrap(), b"");
        assert_eq!(fs.write_file("/f/x", b""), Err(Error::NotDir));
    });
    let mut small = Memory::new(16 * MIB);
    assert_eq!(fat::format(&mut small, "X", 1, 0), Err(Error::Invalid));
    assert!(fat::Fat::mount(&mut small).is_err());
}

/// Writes `build/jako-disk-test.img` for a check with the host's tools
/// (`fsck.fat`): run with `--ignored`.
#[test]
#[ignore]
fn write_image_for_host_tools() {
    extern crate std;
    let (d, ()) = with_fat(|fs| {
        fs.mkdir_all("/boot/limine").unwrap();
        fs.mkdir_all("/jako/gen-1").unwrap();
        fs.write_file("/boot/limine/limine-bios.sys", &alloc::vec![3u8; 300_000])
            .unwrap();
        fs.write_file("/boot/limine/limine.conf", b"timeout: 3\n")
            .unwrap();
        for i in 0..30 {
            fs.write_file(
                &alloc::format!("/jako/gen-1/long-file-name-{i}.bin"),
                &[i as u8; 700],
            )
            .unwrap();
        }
        fs.remove("/jako/gen-1/long-file-name-3.bin").unwrap();
    });
    let (_, esp) = esp_disk();
    let at = esp.first as usize * SECTOR;
    let end = (esp.last as usize + 1) * SECTOR;
    std::fs::write("../../build/jako-disk-test.img", &d.0[at..end]).unwrap();
}

/// Reads an image `mkfs.fat` made (`build/mkfs-test.img`, if present).
#[test]
#[ignore]
fn reads_what_mkfs_fat_made() {
    extern crate std;
    let bytes = std::fs::read("../../build/mkfs-test.img").unwrap();
    let mut m = Memory(bytes);
    let mut fs = fat::Fat::mount(&mut m).unwrap();
    fs.write_file("/from-jako.txt", b"hello").unwrap();
    assert_eq!(fs.read_file("/from-jako.txt").unwrap(), b"hello");
    std::fs::write("../../build/mkfs-test.img", &m.0).unwrap();
}

#[test]
fn boot_conf_round_trips_and_changes_one_sector_at_a_time() {
    use boot::*;
    let g1 = Slot {
        generation: 1,
        cmdline: String::from("gen=1"),
    };
    let g2 = Slot {
        generation: 2,
        cmdline: String::from("gen=2 trial"),
    };
    let c = conf(1, 3, &[Some(g1.clone()), None, None]).unwrap();
    assert_eq!(c.len(), CONF_SIZE);
    let (d, slots) = parse(&c).unwrap();
    assert_eq!(d, 1);
    assert_eq!(slots, [Some(g1.clone()), None, None]);
    // Filling slot 2 and switching the default each change one sector.
    let c2 = conf(2, 3, &[Some(g1.clone()), Some(g2.clone()), None]).unwrap();
    let diff: Vec<usize> = (0..CONF_SIZE / SECTOR)
        .filter(|&i| c[i * SECTOR..(i + 1) * SECTOR] != c2[i * SECTOR..(i + 1) * SECTOR])
        .collect();
    assert_eq!(diff, [0, 2]);
    assert_eq!(parse(&c2).unwrap(), (2, [Some(g1), Some(g2), None]));
    let text = core::str::from_utf8(&c2).unwrap();
    assert!(text.contains("default_entry: 2\n"));
    assert!(text.contains("path: boot():/jako/gen-2/kernel\n"));
    assert!(text.contains("module_path: boot():/jako/gen-2/initramfs.tar\n"));
    assert!(text.contains("/(free slot 3)\n"));
    assert_eq!(gen_of("test=u gen=12 x"), Some(12));
    assert_eq!(gen_of("test=u"), None);
    assert!(
        slot_sector(
            1,
            Some(&Slot {
                generation: 1,
                cmdline: String::from("a\nb")
            })
        )
        .is_err()
    );
}

#[test]
fn upgrade_state_and_manifest_round_trip() {
    use boot::*;
    let s = State {
        phase: Phase::Trial,
        good: 1,
        trial: 2,
        rolled_back_from: 0,
    };
    assert_eq!(State::decode(&s.encode()), Some(s));
    let t = State {
        phase: Phase::Trying,
        ..s
    };
    assert_eq!(State::decode(&t.encode()), Some(t));
    assert_eq!(State::decode(b"phase = what\n"), None);
    let m = Manifest::of(2, "gen=2 test=m12", b"kernel bytes", b"initramfs bytes");
    let back = Manifest::decode(&m.encode()).unwrap();
    assert_eq!(back, m);
    assert!(back.kernel_ok(b"kernel bytes"));
    assert!(!back.kernel_ok(b"kernel bytez"));
    assert!(back.initramfs_ok(b"initramfs bytes"));
    // The command line must name the same generation.
    let bad = Manifest::of(3, "gen=2", b"", b"");
    assert_eq!(Manifest::decode(&bad.encode()), None);
    assert_eq!(
        boot::hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn a_new_generation_takes_a_free_slot_or_the_oldest_spare() {
    use boot::*;
    let s = |g| {
        Some(Slot {
            generation: g,
            cmdline: String::new(),
        })
    };
    assert_eq!(slot_for_new(&[s(1), None, None], 1, 1), Some(2));
    assert_eq!(slot_for_new(&[s(4), s(2), s(3)], 1, 3), Some(2));
    assert_eq!(slot_for_new(&[s(4), s(5), s(3)], 1, 2), Some(3));
    assert_eq!(slot_for_new(&[s(1), s(2), s(3)], 1, 2), Some(3));
}

#[test]
fn a_bundle_is_a_tar_with_the_marker_first() {
    use bundle::*;
    let mut img = Vec::new();
    let mut add = |name: &str, data: &[u8]| {
        img.extend_from_slice(&header(name, data.len() as u64).unwrap());
        img.extend_from_slice(data);
        img.resize(padded(img.len() as u64) as usize, 0);
    };
    add(MARK, &mark(7));
    add(MANIFEST, b"generation = 2\n");
    add(KERNEL, &[0xAB; 1000]);
    let mut d = Memory::new(16);
    d.0[..img.len()].copy_from_slice(&img);
    assert!(is_bundle(&d.0[..SECTOR]));
    let e = index(&mut d).unwrap();
    assert_eq!(e.len(), 3);
    assert_eq!(cut_of(&d.0[MARK_BODY as usize..][..SECTOR]), 7);
    let k = find(&e, KERNEL).unwrap();
    assert_eq!((k.offset, k.size), (5 * SECTOR as u64, 1000));
    assert_eq!(d.0[k.offset as usize + 999], 0xAB);
    // Not a bundle: a tar whose first entry is something else.
    let mut other = Memory::new(4);
    other.0[..SECTOR].copy_from_slice(&header("x", 0).unwrap());
    assert_eq!(index(&mut other), Err(Error::Corrupt));
    assert!(!is_bundle(&[0u8; SECTOR]));
}

#[test]
fn install_writes_a_bootable_layout() {
    use crate::install::{self, BiosStage, Files, Ids};
    let sectors = 600 * 2048;
    let mut dev = Memory::new(sectors);
    let code = [0xEBu8; 440];
    let stage2 = alloc::vec![0x5A; 3 * 512 + 7];
    let files = Files {
        bootx64: b"uefi64",
        bootia32: Some(b"uefi32"),
        limine_bios_sys: b"stage3",
        kernel: b"kernel bytes",
        initramfs: b"initramfs bytes",
        cmdline: "jako.desktop",
        bios: Some(BiosStage {
            boot_code: &code,
            stage2: &stage2,
        }),
    };
    let mut steps = Vec::new();
    let data = install::write(&mut dev, &files, Ids::FIXED, 0, &mut |s| {
        steps.push(String::from(s))
    })
    .unwrap();
    assert!(steps.len() >= 5);
    let parts = gpt::read(&mut dev).unwrap();
    assert_eq!(parts.len(), 3);
    let esp = gpt::find(&parts, gpt::ESP).unwrap().clone();
    assert_eq!(esp.first, install::ESP_START);
    assert_eq!(gpt::find(&parts, gpt::JAKOFS).unwrap(), &data);
    // The data partition takes the rest, in whole MiB.
    assert_eq!((data.last + 1 - data.first) % 2048, 0);
    assert!(data.last <= gpt::last_usable(sectors));
    // The boot code and stage 2 are where bios-install puts them; the
    // protective MBR's partition entry and signature are kept.
    let mut mbr = alloc::vec![0u8; 512];
    dev.read(0, &mut mbr).unwrap();
    assert_eq!(&mbr[..440], &code[..]);
    assert_eq!(mbr[450], 0xEE);
    assert_eq!(&mbr[510..], &[0x55, 0xAA]);
    let mut s2 = alloc::vec![0u8; 4 * 512];
    dev.read(gpt::FIRST_USABLE, &mut s2).unwrap();
    assert_eq!(&s2[..stage2.len()], &stage2[..]);
    let mut p = Part::new(&mut dev, esp.first, esp.sectors()).unwrap();
    let mut fs = fat::Fat::mount(&mut p).unwrap();
    assert_eq!(fs.read_file("/EFI/BOOT/BOOTIA32.EFI").unwrap(), b"uefi32");
    assert_eq!(
        fs.read_file(&boot::kernel_path(1)).unwrap(),
        b"kernel bytes"
    );
    let conf = fs.read_file(boot::CONF).unwrap();
    let conf = String::from_utf8(conf).unwrap();
    assert!(conf.contains("cmdline: gen=1 jako.desktop"), "{conf}");
    // Too small a disk is refused.
    let mut small = Memory::new(100 * 2048);
    assert!(install::write(&mut small, &files, Ids::FIXED, 0, &mut |_| {}).is_err());
}
