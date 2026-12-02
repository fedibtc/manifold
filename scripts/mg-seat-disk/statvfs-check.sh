#!/usr/bin/env bash
# PROTOTYPE: in the vm.nix guest with three 8 GiB disks (serials benchdata,
# d2, d3), print what statvfs f_blocks*f_frsize (MG's data_filesystem_bytes)
# reports for storage layouts where the data dir is not the whole drive.
set -uxo pipefail
export PATH=/run/current-system/sw/bin:$PATH
b=/dev/disk/by-id/virtio-benchdata; c=/dev/disk/by-id/virtio-d2; d=/dev/disk/by-id/virtio-d3
size() { python3 -c "import os,sys;s=os.statvfs(sys.argv[1]);print(sys.argv[2], s.f_blocks*s.f_frsize)" "$1" "$2"; }
echo "raw disk bytes: $(blockdev --getsize64 $b)"

zpool create -f -o ashift=12 -O mountpoint=none tank $b
zfs create -o mountpoint=/z/mg tank/mg; zfs create -o mountpoint=/z/media tank/media
size /z/mg "zfs dataset, pool empty"
dd if=/dev/urandom of=/z/media/fill bs=1M count=4096 status=none; sync; zpool sync tank
size /z/mg "zfs dataset, 4 GiB in a sibling dataset"
zfs set quota=1G tank/mg; size /z/mg "zfs dataset with quota=1G"
zfs set quota=none tank/mg; zfs set refreservation=none tank/mg
zfs create -V 2G tank/vol; sleep 2; mkfs.ext4 -q /dev/zvol/tank/vol; mkdir -p /z/vol; mount /dev/zvol/tank/vol /z/vol
size /z/vol "ext4 on a 2 GiB zvol"
umount /z/vol; zpool destroy tank
zpool create -f -o ashift=12 -O mountpoint=/m tankm mirror $c $d
size /m "zfs mirror of two 8 GiB disks"
zpool destroy tankm

mkfs.btrfs -q -f -d raid1 -m raid1 $c $d; mkdir -p /b; mount $c /b
size /b "btrfs raid1 of two 8 GiB disks"; btrfs filesystem usage -b /b | head -8
umount /b
mkfs.btrfs -q -f -d single -m raid1 $c $d; mount $c /b
size /b "btrfs single-data over two 8 GiB disks"
btrfs subvolume create /b/sv; btrfs quota enable /b; btrfs qgroup limit 1G /b/sv
size /b/sv "btrfs subvolume with 1G qgroup limit"
umount /b

wipefs -a $b; pvcreate -y $b; vgcreate vg $b; lvcreate -y -L 2G -n mg vg
mkfs.ext4 -q /dev/vg/mg; mkdir -p /l; mount /dev/vg/mg /l
size /l "ext4 on a 2 GiB LV of an 8 GiB VG"
mkdir -p /l/vol /mnt/bind; mount --bind /l/vol /mnt/bind
size /mnt/bind "bind mount (Docker volume) of the LV"
mkdir -p /l/upper /l/work /mnt/ovl /tmp/lower
mount -t overlay overlay -o lowerdir=/tmp/lower,upperdir=/l/upper,workdir=/l/work /mnt/ovl
size /mnt/ovl "overlayfs (container writable layer) on the LV"
size / "VM root (data dir inside the container image on the root disk)"
