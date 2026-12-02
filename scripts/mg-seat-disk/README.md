# PROTOTYPE: MG seat disk writes at the block level

This harness measures how many bytes and write IOs reach the data disk for
12 seats (3 federations of 4) in three hosting modes: `procs` (one fedimintd
process per seat, as shipped), `multi` (one process with separate RocksDBs),
and `multi-shared` (one process with one RocksDB partitioned by seat prefix).
Each run gets its own NixOS VM and its own raw data disk, and nothing else
writes to that disk.

- `vm.nix` defines the guest: 4 vCPU, 4 GiB RAM, ZFS and btrfs support.
- `run-in-vm.sh` runs in the guest. It formats `/dev/disk/by-id/virtio-benchdata`
  and keeps a regtest bitcoind on the root disk mining one block every 60 s.
  Then it runs `scripts/mg-seat-bench.py` with the run dir on the data disk and
  the seat logs on the root disk.
  - ext4 (Umbrel): `mkfs.ext4` defaults, mounted `rw,relatime`.
  - btrfs (StartOS): `mkfs.btrfs` defaults (metadata DUP), mounted without
    options, which gives `ssd,discard=async,space_cache=v2`. Set `NOCOW=1`
    for `chattr +C` on the data root.
  - zfs: `ashift=12`, `compression=lz4`, `relatime=on`.
- `scripts/mg-seat-bench.py --disk-dev` records these counters at window
  edges and every 60 s:
  - `/proc/diskstats` for the data disk;
  - ext4 `lifetime_write_kbytes`, ZFS objset `nwritten`, btrfs `commit_stats`;
  - process `write_bytes`.
- `MG_BENCH_DB_CHECKPOINT_RETENTION=0` (env for `mg-seat-bench multi`) turns
  off the per-session checkpoint, which is the shared-store design of #457.
- `statvfs-check.sh` answers the side question: what `data_filesystem_bytes`
  reports on ZFS datasets, btrfs multi-device, LVM, bind mounts and overlayfs.
- `analyze.py RUN_DIR...` gives GB and write IOs per seat per hour for each
  window and layer.

Host side. The data disk is attached as

    -drive file=data.raw,format=raw,if=none,id=data,cache=none,aio=native,discard=unmap
    -device virtio-blk-pci,drive=data,serial=benchdata,logical_block_size=4096,physical_block_size=4096
    -qmp unix:qmp.sock,server=on,wait=off

and QMP `query-blockstats` is sampled every 60 s. Its `wr_bytes` is what QEMU
wrote to the image file. The VM is started with

    nix build --impure -o .vm-result --expr '(import ./scripts/mg-seat-disk/vm.nix {
      nixpkgs = (builtins.getFlake "path:'$PWD'").inputs.nixpkgs; })'
    BENCH_SHARE=$run/share NIX_DISK_IMAGE=$run/root.qcow2 QEMU_OPTS="..." .vm-result/bin/run-seatbench-vm

where `$run/share` holds `params.env` (FS, MODE, WARMUP, IDLE, LOAD,
BLOCK_EVERY, FEDERATIONS, PEERS, optional BENCH_ENV and NOCOW),
`run-in-vm.sh`, `mg-seat-bench.py` and a release `fleet-manager`.
