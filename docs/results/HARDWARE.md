# Hardware report (M13a, ADR-0038, ADR-0051)

What Jako does on real machines. Each entry is filled in from a boot of a
USB stick: the **"This computer"** section of Settings (F6) shows the same
report the kernel prints on serial as `jako: hw: ...` lines.

## How to test a machine

1. `cargo xtask iso` builds `build/jako.iso` (a hybrid image: it boots
   from a USB stick on BIOS and UEFI machines).
2. Write it to a stick you can erase: `sudo dd if=build/jako.iso of=/dev/sdX bs=4M conv=fsync`
   (check `sdX` with `lsblk` first: everything on it is lost).
3. In the firmware setup: Secure Boot **off** (ADR-0038); boot from USB.
   Nothing is written to the internal disk.
4. On the desktop: F6 (Settings) shows "This computer"; F7 opens a
   terminal (`cat /proc/cpuinfo`, `ls`); Ctrl+Alt+Delete powers off
   through ACPI.
5. Record below: the report, and for each line of the checklist whether
   it works.

Checklist: boots (BIOS / UEFI) · display · keyboard · mouse/touchpad ·
all CPUs online · disks seen (do not write to them) · USB keyboard ·
power-off · reboot.

## QEMU (`cargo xtask test-hw`, 2026-12-09)

| Machine | Firmware | CPUs | APIC | Disk | Input | Ends by | Result |
|---|---|---|---|---|---|---|---|
| `pc` | SeaBIOS | 1 | x2APIC | virtio | PS/2 | S5 | ✅ |
| `q35,i8042=off` | OVMF | 8 | x2APIC | AHCI | USB kbd + mouse | reset register | ✅ |
| `q35` | OVMF | 4 | x2APIC | NVMe | PS/2 | S5 (TSC from HPET) | ✅ |
| `q35,i8042=off` | SeaBIOS | 8 | x2APIC | NVMe | USB kbd + mouse | reset register | ✅ |
| `pc` | OVMF | 1 | x2APIC | AHCI | PS/2 + USB | S5 | ✅ |
| `q35` (TCG) | SeaBIOS | 2 | xAPIC | AHCI | PS/2 | S5 | ✅ |

## Real machines

### HP EliteBook 645 G10 (AMD Ryzen 7 PRO 7730U, UEFI) — not booted yet

The build host itself (its CPU appears in the QEMU reports under KVM).
Expected to be UEFI-only (ADR-0049); boots from USB only, never installed
to its internal disk. Its internal keyboard and touchpad are probably on
the i8042 (or I2C-HID, which Jako does not have); an external USB keyboard
plugged directly into a port works through xHCI, one through a hub or a
dock does not yet.

### A BIOS-era machine — none available yet
