# PROTOTYPE: a NixOS guest for measuring MG seat disk writes at the block
# level. The host passes a raw data disk (serial `benchdata`) and shares a
# directory at /bench holding params.env, the binary, and the results; the
# guest formats the disk, runs one bench, writes results, and powers off.
#
#   nix build --impure --expr '(import ./scripts/mg-seat-disk/vm.nix {
#     nixpkgs = (builtins.getFlake "path:'$PWD'").inputs.nixpkgs; })'
{ nixpkgs }:
(nixpkgs.lib.nixosSystem {
  system = "x86_64-linux";
  modules = [
    "${nixpkgs}/nixos/modules/virtualisation/qemu-vm.nix"
    ({ config, pkgs, ... }: {
      system.stateVersion = "25.11";
      networking.hostName = "seatbench";
      networking.hostId = "8425e349"; # ZFS needs one
      boot.supportedFilesystems = [ "zfs" "btrfs" ];
      boot.zfs.forceImportRoot = false;
      services.getty.autologinUser = "root";
      documentation.enable = false;
      virtualisation = {
        memorySize = 4096;
        cores = 4;
        diskSize = 16384;
        graphics = false;
        sharedDirectories.bench = {
          source = "$BENCH_SHARE";
          target = "/bench";
        };
      };
      environment.systemPackages = with pkgs; [
        python3 bitcoind btrfs-progs e2fsprogs util-linux procps sysstat
      ];
      systemd.services.seat-bench = {
        wantedBy = [ "multi-user.target" ];
        after = [ "multi-user.target" ];
        path = with pkgs; [
          bash coreutils python3 bitcoind btrfs-progs e2fsprogs util-linux
          procps config.boot.zfs.package gnugrep gawk systemd
        ];
        serviceConfig = { Type = "oneshot"; TimeoutStartSec = "infinity"; };
        script = "bash /bench/run-in-vm.sh > /bench/out/guest.log 2>&1; systemctl poweroff";
      };
    })
  ];
}).config.system.build.vm
