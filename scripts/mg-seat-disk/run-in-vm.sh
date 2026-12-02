#!/usr/bin/env bash
# PROTOTYPE: runs inside the vm.nix guest. Formats the data disk with $FS,
# starts a regtest bitcoind (on the root disk) that keeps mining, runs one
# mg-seat-bench.py mode with its run dir on the data disk, and leaves the
# results in /bench/out. See ./README.md.
set -euxo pipefail
. /bench/params.env
out=/bench/out
date +%s > $out/guest-start
dev=$(basename "$(readlink -f /dev/disk/by-id/virtio-benchdata)")
cat /sys/block/$dev/queue/rotational > $out/rotational-reported
# Real MG hosts run on SSDs; btrfs picks its `ssd` allocator from this flag.
echo 0 > /sys/block/$dev/queue/rotational
mkdir -p /data
case $FS in
  ext4) # Umbrel: mkfs.ext4 defaults, mounted with defaults (rw,relatime)
    # Inode tables written now so ext4lazyinit does not write during windows.
    mkfs.ext4 -F -E lazy_itable_init=0,lazy_journal_init=0 /dev/$dev
    mount /dev/$dev /data ;;
  btrfs) # StartOS: mkfs.btrfs defaults, mounted without options
    mkfs.btrfs -f /dev/$dev
    mount /dev/$dev /data ;;
  zfs) # common ZFS host defaults (Proxmox/TrueNAS-like)
    zpool create -f -o ashift=12 -O compression=lz4 -O atime=on -O relatime=on \
      -O mountpoint=none benchpool /dev/$dev
    zfs create -o mountpoint=/data benchpool/data
    zfs get -H compression,recordsize,atime,relatime,sync,xattr,logbias benchpool/data > $out/zfs-props.txt ;;
esac
# NOCOW=1: files created under /data inherit No_COW (btrfs nodatacow: no data
# CoW, no data checksums, no compression), like chattr +C on the DB dir.
if [ "${NOCOW:-0}" = 1 ]; then chattr +C /data; lsattr -d /data > $out/lsattr.txt; fi
findmnt -no SOURCE,FSTYPE,OPTIONS /data > $out/mount.txt
sync; sleep 5

mkdir -p /opt/bench /root/logs /var/lib/btc
cp /bench/fleet-manager /opt/bench/fleet-manager
ln -sf fleet-manager /opt/bench/fedimintd
ln -sf fleet-manager /opt/bench/mg-seat-bench

bitcoind -regtest -server -daemon -datadir=/var/lib/btc -rpcport=48443 \
  -rpcuser=bench -rpcpassword=bench -fallbackfee=0.0002 -txindex=1
cli() { bitcoin-cli -regtest -datadir=/var/lib/btc -rpcport=48443 -rpcuser=bench -rpcpassword=bench "$@"; }
for _ in $(seq 60); do cli getblockchaininfo >/dev/null 2>&1 && break; sleep 1; done
cli createwallet miner >/dev/null
addr=$(cli getnewaddress)
cli generatetoaddress 101 "$addr" >/dev/null
( while true; do sleep "$BLOCK_EVERY"; cli generatetoaddress 1 "$addr" >/dev/null || true; done ) &
miner=$!

cd /root
/opt/bench/mg-seat-bench gen --out /root/gen --federations "$FEDERATIONS" --peers "$PEERS" --base-port 20000
last=$(( FEDERATIONS * PEERS - 1 ))
python3 /bench/mg-seat-bench.py --bin /opt/bench/fleet-manager --gen /root/gen \
  --mode "$MODE" --seats "0-$last" --run-dir /data/run --log-dir /root/logs \
  --disk-dev "$dev" --timeseries $out/timeseries.jsonl --ts-interval 60 \
  --warmup "$WARMUP" --idle "$IDLE" --load "$LOAD" ${BENCH_ENV:+--env "$BENCH_ENV"} > $out/result.json
cat /proc/fs/jbd2/*/info > $out/jbd2-info.txt 2>/dev/null || true

kill $miner || true
du -sb /data/run > $out/du-apparent.txt
du -s --block-size=1 /data/run > $out/du-allocated.txt
du -s --block-size=1 /data/run/seat-*/data/db_checkpoints /data/run/shared.db 2>/dev/null > $out/du-parts.txt || true
df -B1 /data > $out/df.txt
cat /proc/diskstats > $out/diskstats-end.txt
case $FS in
  btrfs) btrfs filesystem df /data > $out/btrfs-df.txt; lsattr -R /data/run | head -40 > $out/lsattr-run.txt; cat /sys/fs/btrfs/*/commit_stats > $out/btrfs-commit-stats.txt ;;
  zfs) zpool iostat -p benchpool > $out/zpool-iostat.txt; zfs get -Hp used,logicalused,compressratio benchpool/data >> $out/zfs-props.txt ;;
esac
du -sb /root/logs > $out/logs-bytes.txt
tail -n 50 /root/logs/* > $out/seat-log-tail.txt 2>&1 || true
date +%s > $out/guest-end
touch $out/done
# Let the host take a QMP sample after the load window closes.
sleep 150
