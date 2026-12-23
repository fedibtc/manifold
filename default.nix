# Nix entrypoint for Manifold (Decentralized Federations) (npins-only, zero flakes).
#
# Uses Fedimint 0.13 (`fedimint-manifold`, fedi-release/v0.13.1)
# independently from `../fedi` (Fedimint 0.12), and patches the local sibling
# `../stability-pool` via plain Nix `pkgs.applyPatches` to adapt it to Fedimint 0.13.
{
  system ? builtins.currentSystem,
  sources ? import ./npins,
  inputs ? null,
  fediPkg ? null,
}:

let
  flakeCompat = if inputs != null then inputs.flakeCompat else import sources.flake-compat;
  callFlake =
    src:
    (flakeCompat {
      src =
        (builtins.removeAttrs src [ "__functor" ])
        // (
          if src ? revision then
            {
              rev = src.revision;
              shortRev = builtins.substring 0 7 src.revision;
            }
          else
            { }
        );
    }).defaultNix;

  fedimintSrc = sources.fedimint-manifold or sources.fedimint;
  npinsSourcesFile = ./npins/sources.json;

  pkgs = import sources.nixpkgs { inherit system; };
  flakebox = if inputs != null then inputs.flakebox else callFlake sources.flakebox;
  dpc-public-skills =
    if inputs != null then inputs.dpc-public-skills else callFlake sources.dpc-public-skills;
  fedimint = if inputs != null then inputs.fedimint-manifold else callFlake fedimintSrc;

  peerbadge-sdk-src = sources.peerbadge-sdk;

  # Pinned standalone npins sources.
  stabilityPoolSrc = sources.stability-pool;
  fediSrc = sources.fedi;
  fediFedimintd =
    if fediPkg != null then
      fediPkg.packages.fedi-fedimintd
    else if builtins.pathExists (sources.fedi + "/default.nix") then
      (import sources.fedi { inherit system; }).packages.fedi-fedimintd
    else
      (callFlake sources.fedi).packages.${system}.fedi-fedimintd;

  # Trust store shipped in the OCI images.
  cacert = pkgs.cacert.override {
    blacklist = [
      "Comodo AAA Services root"
      # "emSign ECC Root CA - G3" was removed upstream in NSS 3.131.1.
    ];
  };
  fedimintPkgs = import sources.nixpkgs {
    inherit system;
    overlays = [ fedimint.overlays.all ];
  };
  projectName = "decentralized-federations";
  pushGatewayVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
  projectSkillNames = [
    "linked-specs"
    "linked-specs-updating"
    "linked-specs-review"
    "linked-specs-claims"
    "linked-specs-claims-verification"
  ];
  retiredReviewSkillNames = [
    # Names before and after the multipart-review rename.
    "dpc-general-multipart-review"
    "dpc-review-coordination"
    "dpc-review-architecture"
    "dpc-review-judgment"
    "dpc-review-maintainability"
    "dpc-review-rust-style"
    "dpc-review-reliability"
    "multipart-review"
    "multipart-review-coordination"
    "multipart-review-architecture"
    "multipart-review-judgment"
    "multipart-review-maintainability"
    "multipart-review-rust-style"
    "multipart-review-reliability"
  ];
  retiredSkillPackages = [
    "dpc-public-skills"
    "maan2003-skills"
  ];
  linkProjectSkills = pkgs.writeShellScriptBin "link-project-skills" ''
    set -eu

    root=$1
    skills_dir="$root/.agents/skills"
    source_dir="${dpc-public-skills.packages.${system}.skills}/share/agents/skills"
    ${pkgs.coreutils}/bin/mkdir -p "$skills_dir"

    remove_imported_link() {
      local target="$skills_dir/$1" destination
      # Read the direct target without resolving it: the store path may
      # have been collected. Preserve even trailing newlines for matching.
      if [ -L "$target" ] &&
         IFS= read -r -d "" destination < <(${pkgs.coreutils}/bin/readlink -z "$target") &&
         [[ "$destination" =~ ^/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-"$2"$ ]]; then
        ${pkgs.coreutils}/bin/rm -f -- "$target"
      fi
    }

    for name in ${pkgs.lib.escapeShellArgs retiredSkillPackages}; do
      remove_imported_link "$name" "$name/share/agents/skills"
    done
    for name in ${pkgs.lib.escapeShellArgs retiredReviewSkillNames}; do
      remove_imported_link "$name" "dpc-public-skills/share/agents/skills/$name"
    done

    for name in ${pkgs.lib.escapeShellArgs projectSkillNames}; do
      target="$skills_dir/$name"
      if [ -e "$target" ] && [ ! -L "$target" ]; then
        printf 'refusing to replace non-symlink: %s\n' "$target" >&2
        exit 1
      fi

      tmp_dir="$(${pkgs.coreutils}/bin/mktemp -d "$skills_dir/.link-project-skills.XXXXXX")"
      trap '${pkgs.coreutils}/bin/rm -rf "$tmp_dir"' EXIT HUP INT TERM
      ${pkgs.coreutils}/bin/ln -s "$source_dir/$name" "$tmp_dir/$name"
      ${pkgs.coreutils}/bin/mv -Tf "$tmp_dir/$name" "$target"
      ${pkgs.coreutils}/bin/rmdir "$tmp_dir"
      trap - EXIT HUP INT TERM
    done

    if exclude_file="$(${pkgs.git}/bin/git -C "$root" rev-parse --path-format=absolute --git-path info/exclude 2>/dev/null)"; then
      ${pkgs.coreutils}/bin/mkdir -p "$(${pkgs.coreutils}/bin/dirname "$exclude_file")"
      ${pkgs.coreutils}/bin/touch "$exclude_file"

      tmp_file="$(${pkgs.coreutils}/bin/mktemp "$exclude_file.XXXXXX")"
      if ${pkgs.gnugrep}/bin/grep -aFvx \
        ${
          pkgs.lib.concatMapStringsSep " " (name: "-e ${pkgs.lib.escapeShellArg "/.agents/skills/${name}"}") (
            retiredSkillPackages ++ retiredReviewSkillNames
          )
        } \
        "$exclude_file" >"$tmp_file" || [ "$?" -eq 1 ]; then
        ${pkgs.coreutils}/bin/mv -f "$tmp_file" "$exclude_file"
      else
        ${pkgs.coreutils}/bin/rm -f "$tmp_file"
        exit 1
      fi

      for name in ${pkgs.lib.escapeShellArgs projectSkillNames}; do
        pattern="/.agents/skills/$name"
        if ! ${pkgs.gnugrep}/bin/grep -Fxq "$pattern" "$exclude_file"; then
          printf '%s\n' "$pattern" >>"$exclude_file"
        fi
      done
    fi
  '';
  # Cargo links this exact source, rather than a tracing-side filter, so
  # the upstream payment retry site cannot format payment authorization,
  # invoice metadata, gateway metadata, or remote error text.
  fedimintPatched = pkgs.applyPatches {
    name = "fedimint-redacted-lightning-payment-logs";
    src = fedimintSrc;
    patches = [
      ./patches/fedimint-redact-lightning-payment-logs.patch
      ./patches/fedimint-mint-recovery-stall-logs.patch
      ./patches/fedimint-dkg-test-pause.patch
      ./patches/fedimint-test-scheduled-shutdown-wait.patch
    ];
  };
  librocksdbSysPatched = pkgs.applyPatches {
    name = "librocksdb-sys-small-occ-lock-buckets";
    src = pkgs.fetchCrate {
      pname = "librocksdb-sys";
      version = "0.17.3+10.4.2";
      hash = "sha256-sqEgsbKycWQTh9s4mZNVLo+fxMfEgR/wlPlViE/hYEM=";
    };
    patches = [
      ./patches/librocksdb-sys-occ-lock-buckets.patch
      ./patches/librocksdb-sys-find-obsolete-files-signal.patch
    ];
  };
  # MG 0.1.5 hotfix + Fedimint 0.13 adaptation applied directly onto
  # `../stability-pool` (or pinned `sources.stability-pool` on standalone export).
  stabilityPoolPatched = pkgs.applyPatches {
    name = "stability-pool-config-version";
    src = stabilityPoolSrc;
    patches = [
      ./patches/stability-pool-config-version.patch
      # Adapts the stability-pool module to the Fedimint 0.13 API.
      ./patches/stability-pool-fedimint-0.13.patch
    ];
  };
  # `fedi` is what .nix-deps/fedi links to.
  mkLinkExternalDeps =
    { fedi }:
    pkgs.writeShellScriptBin "link-external-deps" ''
      set -eu

      root=$1
      parent="$root/.nix-deps"
      mkdir -p "$parent"

      link_dependency() {
        name=$1
        target=$2
        link="$parent/$name"

        if [ -e "$link" ] && [ ! -L "$link" ]; then
          echo "refusing to replace non-symlink: $link" >&2
          exit 1
        fi

        tmp_dir="$(${pkgs.coreutils}/bin/mktemp -d "$parent/.link-external-deps.XXXXXX")"
        trap '${pkgs.coreutils}/bin/rm -rf "$tmp_dir"' EXIT HUP INT TERM
        ln -s "$target" "$tmp_dir/$name"

        # Rename is atomic, so concurrent dev-shell entries converge on the
        # same link instead of racing through an unlink/create window.
        ${pkgs.coreutils}/bin/mv -Tf "$tmp_dir/$name" "$link"
        ${pkgs.coreutils}/bin/rmdir "$tmp_dir"
        trap - EXIT HUP INT TERM
      }

      link_dependency peerbadge-sdk ${peerbadge-sdk-src}
      link_dependency fedimint ${fedimintPatched}
      link_dependency stability-pool ${stabilityPoolPatched}
      link_dependency fedi ${fedi}
      link_dependency librocksdb-sys ${librocksdbSysPatched}
    '';
  linkExternalDeps = mkLinkExternalDeps { fedi = fediSrc; };

  flakeboxLib = flakebox.lib.mkLib pkgs {
    config = {
      github.ci.buildOutputs = [ ".#ci.workspace" ];
      just.importPaths = [ "justfile.custom.just" ];
      just.rules.watch.enable = false;
      rootDir.".envrc".text = pkgs.lib.mkAfter ''
        source_env_if_exists .envrc.local
      '';
      cargo.pre-commit.cargo-lock.enable = false;
      git.pre-commit.hooks.cargo_lock = ''
        # Cargo resolves fedimint/peerbadge-sdk through .nix-deps
        # symlinks that the dev shell creates; (re)link them so this
        # check doesn't fail deep inside cargo when they are missing.
        if command -v link-external-deps >/dev/null 2>&1; then
          _git_root="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
          if [ -f "$_git_root/manifold/Cargo.toml" ]; then
            link-external-deps "$_git_root/manifold"
          else
            link-external-deps "$_git_root"
          fi
        else
          for dep in $(grep -oE '"\.nix-deps/[A-Za-z0-9_-]+' Cargo.toml | cut -d'"' -f2 | sort -u); do
            if [ ! -e "$dep" ]; then
              >&2 echo "$dep is missing; enter the dev shell once ('nix-shell') to create it."
              return 1
            fi
          done
        fi

        # https://users.rust-lang.org/t/check-if-the-cargo-lock-is-up-to-date-without-building-anything/91048/5
        flakebox-in-each-cargo-workspace cargo update --workspace --locked -q
      '';
      toolchain.components = [
        "rustc"
        "cargo"
        "clippy"
        "rust-analyzer"
        "rust-src"
        "rustfmt"
      ];
    };
  };

  buildPaths = [
    ".config/nextest.toml"
    "Cargo.toml"
    "Cargo.lock"
    "crates"
    "docs/telemetry/fedimint-metrics-v0.13.1-fedi3.6.tsv"
    "docs/telemetry/fedimint-metrics-v0.11.1-fedi15-seat-scrape.txt"
    "operator-ui/packages/types/fixtures"
    "operator-ui/packages/types/src/generated"
  ];
  markdownPackageMetadata = map toString [
    ./crates/defe-api/README.md
    ./crates/defe-portalloc/README.md
    ./crates/operator-ui-auth/README.md
    ./crates/tests-e2e/README.md
  ];

  buildSrc = flakeboxLib.source.fromPaths {
    root = ./.;
    paths = buildPaths;
    filter =
      path: type:
      let
        baseName = builtins.baseNameOf path;
      in
      (type != "directory" || baseName != "specs")
      && (
        type != "regular"
        || !pkgs.lib.hasSuffix ".md" baseName
        || builtins.elem (toString path) markdownPackageMetadata
      );
  };

  multiBuild = (flakeboxLib.craneMultiBuild { }) (
    craneLib':
    let
      craneLib = craneLib'.overrideArgs {
        pname = projectName;
        src = buildSrc;
        nativeBuildInputs = [
          pkgs.cmake
          pkgs.pkg-config
        ];
        dontUseCmakeConfigure = true;
        env.RUSTDOCFLAGS = "-D warnings";
        env.JEMALLOC_SYS_WITH_LG_PAGE = "16";
        postPatch = ''
          ${linkExternalDeps}/bin/link-external-deps .
          ln -sfn ${fediSrc} "$(dirname "$PWD")/fedi"
        '';
      };
    in
    rec {
      workspaceDeps = craneLib.buildWorkspaceDepsOnly { };

      workspace = craneLib.buildWorkspace {
        cargoArtifacts = workspaceDeps;
      };

      defe = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p defe";
      };

      manifoldTestIssuer = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p devmon --bin manifold-test-issuer";
      };

      faCli = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p fa-cli --bin fa-cli";
        env.FEDIMINT_BUILD_FORCE_GIT_HASH = fedimintSourceRev;
      };

      pushGateway = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p fedi-decentralized-push-gateway";
      };

      cloudFmanTelemetry = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p fedi-decentralized-cloud-mg-telemetry";
      };

      liquidityManagerDaemon = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p fedi-decentralized-liquidity-manager-daemon --features embedded-operator-ui";
        env.FLIP_OPERATOR_UI_DIST_DIR = "${operatorUi}/srv/flip";
      };

      fleetManager = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p mg --bin fleet-manager -p mg-cli --bin fman-cli --features mg/embedded-operator-ui";
        env.MG_OPERATOR_UI_DIST_DIR = "${operatorUi}/srv/mg";
        env.FEDIMINT_BUILD_FORCE_GIT_HASH = fedimintSourceRev;
      };

      setupPaymentPublisher = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
        cargoExtraArgs = "-p setup-payment-publisher";
      };

      testArtifacts = craneLib.mkCargoDerivation {
        pname = "${projectName}-nextest-artifacts";
        cargoArtifacts = workspaceDeps;
        doCheck = false;
        nativeBuildInputs = [
          pkgs.cmake
          pkgs.cargo-nextest
          pkgs.pkg-config
        ];
        buildPhaseCargoCommand = ''
          cargo nextest run --no-run \
            ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} \
            --features fedi-decentralized-cloud-mg-telemetry/defe-test-support \
            --workspace
        '';
      };

      runtimeBins = craneLib.buildPackage {
        cargoArtifacts = testArtifacts;
        cargoExtraArgs = "-p defe --bin defe -p devmon --bin manifold-test-issuer -p fedi-decentralized-cloud-mg-telemetry --bin fedi-decentralized-cloud-fman-telemetry -p fedi-decentralized-push-gateway --bin fedi-decentralized-push-gateway -p fedi-decentralized-liquidity-manager-daemon --bin liquidity-manager-daemon -p mg --bin fleet-manager -p mg-cli --bin fman-cli -p fa-cli --bin fa-cli --features fedi-decentralized-liquidity-manager-daemon/embedded-operator-ui,mg/embedded-operator-ui";
        env.FLIP_OPERATOR_UI_DIST_DIR = "${operatorUi}/srv/flip";
        env.MG_OPERATOR_UI_DIST_DIR = "${operatorUi}/srv/mg";
        env.FEDIMINT_BUILD_FORCE_GIT_HASH = fedimintSourceRev;
      };

      tests =
        let
          workspaceTestArgs = "--workspace --features fedi-decentralized-cloud-mg-telemetry/defe-test-support";
        in
        craneLib.mkCargoDerivation {
          pname = if pkgs.stdenv.isDarwin then "df-nextest" else "${projectName}-nextest";
          cargoArtifacts = testArtifacts;
          doCheck = true;
          doInstallCargoArtifacts = false;
          env = {
            NEXTEST_SHOW_PROGRESS = "none";
            NEXTEST_STATUS_LEVEL = "none";
          };
          nativeBuildInputs = [
            pkgs.cargo-nextest
            pkgs.nostr-rs-relay
          ];
          buildPhaseCargoCommand = "mkdir -p $out";
          checkPhaseCargoCommand = ''
            export DEV_DEFE_PORTALLOC_DATA_DIR="$TMPDIR/defe-portalloc"
            export FA_CLI_TEST_BIN=${runtimeBins}/bin/fa-cli
            export MG_E2E=1
            export MG_E2E_MANIFOLD_GUARDIAN_BIN=${runtimeBins}/bin/fleet-manager
            export MG_E2E_MG_CLI_BIN=${runtimeBins}/bin/fman-cli
            export MG_E2E_FA_CLI_BIN=${runtimeBins}/bin/fa-cli
            export MG_E2E_FEDIMINT_CLI_BIN=${fedimint.packages.${system}.fedimint-cli}/bin/fedimint-cli
            export MG_E2E_BITCOIN_CLI_BIN=${pkgs.bitcoind}/bin/bitcoin-cli
            export MG_E2E_ESPLORA_BIN=${fedimintPkgs.esplora-electrs}/bin/esplora
            export FLIP_E2E_GATEWAYD_BIN=${fedimint.packages.${system}.gatewayd}/bin/gatewayd
            export FLIP_E2E_GATEWAY_CLI_BIN=${fedimint.packages.${system}.gateway-cli}/bin/gateway-cli
            export FLIP_E2E_FEDIMINTD_BIN=${fedimint.packages.${system}.fedimintd}/bin/fedimintd
            export FLIP_E2E_FEDIMINT_CLI_BIN=${fedimint.packages.${system}.fedimint-cli}/bin/fedimint-cli
            export FLIP_E2E_SP_FEDIMINTD_BIN=${fediFedimintd}/bin/fedimintd
            export FLIP_E2E_ESPLORA_BIN=${fedimintPkgs.esplora-electrs}/bin/esplora
            export FLIP_E2E_BITCOIN_CLI_BIN=${pkgs.bitcoind}/bin/bitcoin-cli
            export FLIP_E2E_LIQUIDITY_MANAGER_DAEMON_BIN=${runtimeBins}/bin/liquidity-manager-daemon
            mkdir -p "$DEV_DEFE_PORTALLOC_DATA_DIR"
            ${runtimeBins}/bin/defe \
              --binary-path ${runtimeBins}/bin \
              --nostr-rs-relay-bin ${pkgs.nostr-rs-relay}/bin/nostr-rs-relay \
              --bitcoind-bin ${pkgs.bitcoind}/bin/bitcoind \
              --gatewayd-bin ${fedimint.packages.${system}.gatewayd}/bin/gatewayd \
              --gateway-cli-bin ${fedimint.packages.${system}.gateway-cli}/bin/gateway-cli \
              exec cargo nextest run \
              ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} \
              ${workspaceTestArgs}
          '';
        };

      clippy = craneLib.cargoClippy {
        cargoArtifacts = workspaceDeps;
        doInstallCargoArtifacts = false;
      };

      # These tests create user and PID namespaces, which the CI sandbox does
      # not allow and the Nix build sandbox does. The manifold-tests lane runs
      # every other test.
      defeEnvSupervisorTests = craneLib.mkCargoDerivation {
        pname = "defe-env-supervisor-tests";
        cargoArtifacts = craneLib.buildDepsOnly {
          pname = "defe-env-supervisor-tests";
          cargoExtraArgs = "--locked -p defe-env";
        };
        doCheck = true;
        doInstallCargoArtifacts = false;
        nativeBuildInputs = [ pkgs.cargo-nextest ];
        buildPhaseCargoCommand = "mkdir -p $out";
        checkPhaseCargoCommand = ''
          cargo nextest run --locked \
            ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} \
            -p defe-env --test descendant_supervisor
        '';
      };

      cargoFmt = craneLib.cargoFmt { };

      cargoDependencyHygiene = craneLib.mkCargoDerivation {
        pname = "${projectName}-dependency-hygiene";
        cargoArtifacts = null;
        doInstallCargoArtifacts = false;
        nativeBuildInputs = [
          pkgs.gnutar
          pkgs.gzip
          pkgs.jq
          pkgs.gawk
        ];
        buildPhaseCargoCommand = ''
          set -eu
          mkdir -p "$out"

          fedimint_root=$(realpath ${fedimintPatched})

          if grep -HnE 'git[[:space:]]*=[[:space:]]*"[^"]*github\.com/fedibtc/fedimint' \
               Cargo.toml $(find crates -name Cargo.toml); then
            echo "error: Fedimint git dependency found in a Cargo manifest above." >&2
            echo "Use a source-neutral version requirement (routed to" >&2
            echo "${fedimintPatched} via [patch]) instead of a git tag/revision." >&2
            exit 1
          fi

          monorepo=$(find ${fedimintPatched} -name Cargo.toml -exec awk '
            /^\[package\]/ { inpkg = 1; next }
            /^\[/ { inpkg = 0 }
            inpkg && /^name[[:space:]]*=/ {
              s = $0; sub(/^[^"]*"/, "", s); sub(/".*/, "", s); print s
            }
          ' {} + | sort -u | tr '\n' ' ')

          offenders_in() {
            jq -r '.packages[] | "\(.name)\t\(.manifest_path)"' "$1" \
            | while IFS="$(printf '\t')" read -r name path; do
                case " $monorepo " in
                  *" $name "*) ;;
                  *) continue ;;
                esac
                canon=$(realpath -m "$path")
                case "$canon" in
                  "$fedimint_root"/*) ;;
                  *) echo "$name -> $canon" ;;
                esac
              done
          }

          cargo metadata --frozen --format-version 1 > "$TMPDIR/metadata.json"
          offenders=$(offenders_in "$TMPDIR/metadata.json")
          if [ -n "$offenders" ]; then
            echo "error: Fedimint monorepo crates not resolved from the pinned" >&2
            echo "Nix source ($fedimint_root):" >&2
            echo "$offenders" >&2
            exit 1
          fi

          printf '{"packages":[{"name":"fedimint-core","manifest_path":"/tmp/alt-fedimint/fedimint-core/Cargo.toml"}]}\n' \
            > "$TMPDIR/alt.json"
          if [ -z "$(offenders_in "$TMPDIR/alt.json")" ]; then
            echo "error: origin validator self-test failed — an alternate-path" >&2
            echo "fedimint-core was not rejected." >&2
            exit 1
          fi

          bad_iroh=$(awk '
            /^\[\[package\]\]/ { name = ""; version = "" }
            /^name = "/ { name = $3; gsub(/"/, "", name) }
            /^version = "/ {
              version = $3; gsub(/"/, "", version)
              if (name ~ /^iroh($|-)/ && (version ~ /^0\.90(\.|$)/ || version ~ /^0\.96(\.|$)/))
                print name " " version
            }
          ' Cargo.lock)
          if [ -n "$bad_iroh" ]; then
            echo "error: forbidden iroh version present in Cargo.lock:" >&2
            echo "$bad_iroh" >&2
            exit 1
          fi
        '';
      };

      ${projectName} = craneLib.buildPackage {
        cargoArtifacts = workspaceDeps;
      };
    }
  );

  treefmt =
    pkgs.runCommand "treefmt-check"
      {
        nativeBuildInputs = [
          pkgs.treefmt
          pkgs.nixfmt
          pkgs.rustfmt
          pkgs.taplo
        ];
        # CI keeps build output in the work tree between runs. Leave it out:
        # it holds generated code that is not formatted, and copying it into
        # the store takes longer than the check.
        src = pkgs.lib.cleanSourceWith {
          src = pkgs.lib.cleanSource ./.;
          filter =
            path: type:
            type != "directory"
            || !builtins.elem (baseNameOf path) [
              "target"
              "node_modules"
              ".nix-deps"
            ];
        };
      }
      ''
        cp -r $src work && chmod -R u+w work
        cd work
        treefmt --ci
        touch $out
      '';

  mkLiquidityManagerDockerImage =
    imagePkgs: liquidityManagerDaemon:
    imagePkgs.dockerTools.buildLayeredImage {
      name = "flip-liquidity-manager";
      tag = pushGatewayVersion;
      contents = [
        liquidityManagerDaemon
        cacert
        imagePkgs.curl
      ];
      config = {
        Entrypoint = [
          "${liquidityManagerDaemon}/bin/liquidity-manager-daemon"
        ];
        Cmd = [
          "run"
          "daemon"
        ];
        Env = [
          "FLIP_DATA_DIR=/var/lib/flip"
          "FLIP_ADMIN_BIND_ADDRESS=0.0.0.0:8173"
          "FLIP_PUBLIC_BIND_ADDRESS=0.0.0.0:8174"
          "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
        ];
        ExposedPorts = {
          "8173/tcp" = { };
          "8174/udp" = { };
        };
        Volumes = {
          "/var/lib/flip" = { };
        };
        Healthcheck = {
          Test = [
            "CMD"
            "${imagePkgs.curl}/bin/curl"
            "-fsS"
            "http://127.0.0.1:8173/health"
          ];
          Interval = 5000000000;
          Timeout = 2000000000;
          Retries = 12;
          StartPeriod = 5000000000;
        };
        WorkingDir = "/var/lib/flip";
        Labels = {
          "org.opencontainers.image.title" = "flip-liquidity-manager";
          "org.opencontainers.image.description" =
            "Federation Liquidity Provisioner daemon for decentralized federations";
          "org.opencontainers.image.version" = pushGatewayVersion;
          "org.opencontainers.image.source" = "https://github.com/fedibtc/manifold";
          "org.opencontainers.image.licenses" = "MIT";
        };
      };
    };
  liquidityManagerDockerImage = releaseImages.liquidityManager;
  liquidityManagerCiDockerImage = mkLiquidityManagerDockerImage pkgs ciRuntimeBins;

  mkCloudFmanTelemetryContainerImage =
    imagePkgs: cloudFmanTelemetry:
    imagePkgs.dockerTools.buildLayeredImage {
      name = "cloud-fman-telemetry";
      tag = pushGatewayVersion;
      contents = [
        cloudFmanTelemetry
        cacert
        imagePkgs.curl
      ];
      fakeRootCommands = ''
        mkdir -p var/lib/cloud-fman-telemetry
        chmod 0700 var/lib/cloud-fman-telemetry
        chown 10001:10001 var/lib/cloud-fman-telemetry
      '';
      config = {
        Entrypoint = [
          "${cloudFmanTelemetry}/bin/fedi-decentralized-cloud-fman-telemetry"
        ];
        Env = [
          "CLOUD_FMAN_TELEMETRY_PUBLIC_BIND=0.0.0.0:8175"
          "CLOUD_FMAN_TELEMETRY_PRIVATE_BIND=0.0.0.0:8176"
          "CLOUD_FMAN_TELEMETRY_DATA_DIR=/var/lib/cloud-fman-telemetry"
          "CLOUD_FMAN_TELEMETRY_KEY_FILE=/run/secrets/cloud-fman-telemetry-key"
          "CLOUD_FMAN_TELEMETRY_METRICS_POLL_SECONDS=1800"
          "CLOUD_FMAN_TELEMETRY_LOG_POLL_SECONDS=300"
          "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
        ];
        User = "10001:10001";
        ExposedPorts = {
          "8175/tcp" = { };
          "8176/tcp" = { };
        };
        Volumes = {
          "/var/lib/cloud-fman-telemetry" = { };
        };
        Healthcheck = {
          Test = [
            "CMD"
            "${imagePkgs.curl}/bin/curl"
            "-fsS"
            "http://127.0.0.1:8176/health"
          ];
          Interval = 10000000000;
          Timeout = 2000000000;
          Retries = 6;
          StartPeriod = 5000000000;
        };
        WorkingDir = "/var/lib/cloud-fman-telemetry";
        Labels = {
          "org.opencontainers.image.title" = "cloud-fman-telemetry";
          "org.opencontainers.image.description" =
            "Private cloud collector for registered Manifold Guardian telemetry";
          "org.opencontainers.image.version" = pushGatewayVersion;
          "org.opencontainers.image.source" = "https://github.com/fedibtc/manifold";
          "org.opencontainers.image.licenses" = "MIT";
        };
      };
    };
  cloudFmanTelemetryContainerImage = releaseImages.cloudFmanTelemetry;
  cloudFmanTelemetryCiContainerImage = mkCloudFmanTelemetryContainerImage pkgs ciRuntimeBins;

  cloudFmanTelemetryContainerImageCheck =
    pkgs.runCommand "cloud-fman-telemetry-oci-image-check"
      {
        nativeBuildInputs = [
          pkgs.jq
          pkgs.python3
          pkgs.skopeo
          pkgs.umoci
        ];
      }
      ''
        tmp=$(mktemp -d)
        skopeo --insecure-policy --tmpdir "$tmp" copy \
          docker-archive:${cloudFmanTelemetryContainerImage} \
          oci:"$tmp/image":checked >/dev/null
        umoci raw unpack --rootless \
          --image "$tmp/image:checked" "$tmp/rootfs"

        mkdir "$tmp/archive"
        tar -xzf ${cloudFmanTelemetryContainerImage} -C "$tmp/archive"
        config_path="$tmp/archive/$(jq -r '.[0].Config' "$tmp/archive/manifest.json")"

        manifest_digest=$(
          jq -r '.manifests[0].digest | sub("^sha256:"; "")' \
            "$tmp/image/index.json"
        )
        manifest_path="$tmp/image/blobs/sha256/$manifest_digest"
        entrypoint=$(jq -r '.config.Entrypoint[0]' "$config_path")
        rootfs="$tmp/rootfs"

        require_world_search() {
          requested=$1
          resolved=$(realpath --canonicalize-existing \
            "$rootfs/''${requested#/}") \
            || { echo "configured path absent from final rootfs: $requested" >&2; exit 1; }
          case "$resolved" in
            "$rootfs" | "$rootfs"/*) ;;
            *) echo "configured path escapes final rootfs: $requested" >&2; exit 1 ;;
          esac
          test "$(stat -c %F "$resolved")" = directory \
            || { echo "configured search path is not a directory: $requested" >&2; exit 1; }

          current=$rootfs
          relative="''${resolved#"$rootfs"}"
          relative="''${relative#/}"
          IFS=/ read -r -a components <<<"$relative"
          for component in "" "''${components[@]}"; do
            if [ -n "$component" ]; then
              current="$current/$component"
            fi
            mode=$(stat -c %a "$current")
            other="''${mode: -1}"
            (( (other & 1) == 1 )) \
              || { echo "UID 10001 cannot search $requested" >&2; exit 1; }
          done
        }

        require_runtime_executable() {
          requested=$1
          resolved=$(realpath --canonicalize-existing \
            "$rootfs/''${requested#/}") \
            || { echo "configured executable absent from final rootfs: $requested" >&2; exit 1; }
          case "$resolved" in
            "$rootfs"/*) ;;
            *) echo "configured executable escapes final rootfs: $requested" >&2; exit 1 ;;
          esac
          test "$(stat -c %F "$resolved")" = "regular file" \
            || { echo "configured executable is not a regular file: $requested" >&2; exit 1; }
          require_world_search "/$(dirname "''${resolved#"$rootfs/"}")"
          mode=$(stat -c %a "$resolved")
          other="''${mode: -1}"
          (( (other & 1) == 1 )) \
            || { echo "UID 10001 cannot execute $requested" >&2; exit 1; }
        }

        require_runtime_executable "$entrypoint"
        healthcheck_executable=$(jq -r '.config.Healthcheck.Test[1]' "$config_path")
        require_runtime_executable "$healthcheck_executable"
        working_dir=$(jq -r '.config.WorkingDir' "$config_path")
        require_world_search "$(dirname "$working_dir")"

        data_dir="$rootfs/var/lib/cloud-fman-telemetry"
        test "$(stat -c '%F:%a' "$data_dir")" = directory:700 \
          || { echo "final data directory is not a mode-0700 directory" >&2; exit 1; }

        final_layer=$(
          jq -r '.layers[-1].digest | sub("^sha256:"; "")' "$manifest_path"
        )
        python3 - "$tmp/image/blobs/sha256/$final_layer" <<'PY'
        import posixpath
        import sys
        import tarfile

        target = "var/lib/cloud-fman-telemetry"
        with tarfile.open(sys.argv[1], mode="r:*") as layer:
            matches = [
                member
                for member in layer.getmembers()
                if posixpath.normpath(member.name.lstrip("/")) == target
            ]

        if len(matches) != 1:
            raise SystemExit(
                f"final layer has {len(matches)} canonical data-directory entries"
            )
        entry = matches[0]
        if not entry.isdir() or (entry.mode & 0o777) != 0o700:
            raise SystemExit("final layer data path is not a mode-0700 directory")
        if (entry.uid, entry.gid) != (10001, 10001):
            raise SystemExit("final layer data directory is not UID/GID 10001")
        PY

        jq -e \
          --arg entrypoint "${multiBuild.cloudFmanTelemetry}/bin/fedi-decentralized-cloud-fman-telemetry" \
          --arg version "${pushGatewayVersion}" \
          '
            .config.Entrypoint == [$entrypoint]
            and .config.Cmd == null
            and .config.User == "10001:10001"
            and .config.WorkingDir == "/var/lib/cloud-fman-telemetry"
            and ((.config.Env | sort) == ([
              "CLOUD_FMAN_TELEMETRY_PUBLIC_BIND=0.0.0.0:8175",
              "CLOUD_FMAN_TELEMETRY_PRIVATE_BIND=0.0.0.0:8176",
              "CLOUD_FMAN_TELEMETRY_DATA_DIR=/var/lib/cloud-fman-telemetry",
              "CLOUD_FMAN_TELEMETRY_KEY_FILE=/run/secrets/cloud-fman-telemetry-key",
              "CLOUD_FMAN_TELEMETRY_METRICS_POLL_SECONDS=1800",
              "CLOUD_FMAN_TELEMETRY_LOG_POLL_SECONDS=300",
              "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
            ] | sort))
            and (.config.Volumes == {
              "/var/lib/cloud-fman-telemetry": {}
            })
            and (.config.ExposedPorts == {
              "8175/tcp": {},
              "8176/tcp": {}
            })
            and (.config.Healthcheck == {
              Test: [
                "CMD",
                "${pkgs.curl}/bin/curl",
                "-fsS",
                "http://127.0.0.1:8176/health"
              ],
              Interval: 10000000000,
              Timeout: 2000000000,
              Retries: 6,
              StartPeriod: 5000000000
            })
            and (.config.Labels["org.opencontainers.image.title"] == "cloud-fman-telemetry")
            and (.config.Labels["org.opencontainers.image.version"] == $version)
            and (.config.Labels["org.opencontainers.image.source"] == "https://github.com/fedibtc/manifold")
            and (.config.Labels["org.opencontainers.image.licenses"] == "MIT")
          ' "$config_path" >/dev/null

        touch "$out"
      '';

  cloudFmanTelemetryCliContract = pkgs.runCommand "cloud-fman-telemetry-cli-contract" { } ''
    help=$(${multiBuild.cloudFmanTelemetry}/bin/fedi-decentralized-cloud-fman-telemetry --help)
    for flag in \
      --public-bind --private-bind --private-bind-isolated \
      --public-base-url --data-dir --key-file \
      --key-id --environment --lease-seconds --metrics-poll-seconds \
      --log-poll-seconds --log-quota-bytes \
      --log-retention-days; do
      printf '%s\n' "$help" | grep -q -- "$flag" \
        || { echo "collector help omits $flag" >&2; exit 1; }
    done
    touch "$out"
  '';

  liquidityManagerContainerImageCheck =
    pkgs.runCommand "liquidity-manager-oci-image-check"
      {
        nativeBuildInputs = [
          pkgs.jq
          pkgs.gnutar
          pkgs.gzip
        ];
      }
      ''
        tmp=$(mktemp -d)
        tar -xzf ${liquidityManagerCiDockerImage} -C "$tmp"
        config_path="$tmp/$(jq -r '.[0].Config' "$tmp/manifest.json")"

        entrypoint=$(jq -r '.config.Entrypoint[0]' "$config_path")
        test -x "$entrypoint" \
          || { echo "configured entrypoint not executable: $entrypoint" >&2; exit 1; }

        jq -e \
          --arg entrypoint "${ciRuntimeBins}/bin/liquidity-manager-daemon" \
          --arg version "${pushGatewayVersion}" \
          '
            .config.Entrypoint == [$entrypoint]
            and .config.Cmd == ["run", "daemon"]
            and .os == "linux"
            and .config.WorkingDir == "/var/lib/flip"
            and (.config.Env | index("FLIP_DATA_DIR=/var/lib/flip"))
            and (.config.Env | index("FLIP_ADMIN_BIND_ADDRESS=0.0.0.0:8173"))
            and (.config.Env | index("FLIP_PUBLIC_BIND_ADDRESS=0.0.0.0:8174"))
            and (.config.Env | any(startswith("SSL_CERT_FILE=")))
            and ((.config.Env // []) | all(test("(?i)(SECRET|TOKEN|PASSWORD)") | not))
            and (.config.Volumes["/var/lib/flip"] == {})
            and (.config.ExposedPorts == {"8173/tcp": {}, "8174/udp": {}})
            and (.config.Labels["org.opencontainers.image.title"] == "flip-liquidity-manager")
            and (.config.Labels["org.opencontainers.image.version"] == $version)
            and (.config.Labels["org.opencontainers.image.source"] == "https://github.com/fedibtc/manifold")
            and (.config.Labels["org.opencontainers.image.licenses"] == "MIT")
          ' "$config_path" >/dev/null

        touch "$out"
      '';

  fleetManagerFedimintd = fedimint.packages.${system}.fedimintd;

  # A label for the commit in `fedimintSourceRev`. The fork has no tag of this name.
  fedimintdRelease = "0.13.1-fedi3.6";
  fedimintSourceRef = "fedi-release/v0.13.1";
  fedimintdDkgVersion = "0.12.0+fedi";
  fedimintdMetricVersion = "0.13.1";
  fedimintSourceRev = "36eae13ea3ca24fe12e2e1ce0ac2e951fc4122a3";
  stabilityPoolSourceRev = "8586e23ce3b7c45c7ed92f18426916387d5c7f98";
  fediSourceRev = "59e406974ccf7d0cd1d719a78e6cc46fd51870e6";

  ciRuntimeBins = multiBuild.ci.runtimeBins;

  mkFleetManagerEntrypoint =
    imagePkgs: fleetManager:
    imagePkgs.writeShellApplication {
      name = "fleet-manager-entrypoint";
      runtimeInputs = [ fleetManager ];
      text = builtins.readFile ./packages/fleet-manager/entrypoint.sh;
    };
  fleetManagerCiEntrypoint = mkFleetManagerEntrypoint pkgs ciRuntimeBins;

  fleetManagerEntrypointPath = "/usr/local/bin/fleet-manager-entrypoint";
  mkFleetManagerEntrypointStable =
    entrypoint:
    pkgs.runCommand "fleet-manager-entrypoint-stable" { } ''
      mkdir -p "$out/usr/local/bin"
      ln -s ${entrypoint}/bin/fleet-manager-entrypoint \
        "$out${fleetManagerEntrypointPath}"
    '';
  fleetManagerCiEntrypointStable = mkFleetManagerEntrypointStable fleetManagerCiEntrypoint;

  mkFleetManagerContainerImage =
    imagePkgs: fleetManager: entrypoint: entrypointStable:
    imagePkgs.dockerTools.buildLayeredImage {
      name = "fleet-manager";
      tag = pushGatewayVersion;
      contents = [
        fleetManager
        entrypointStable
        cacert
      ];
      config = {
        Entrypoint = [ "${entrypoint}/bin/fleet-manager-entrypoint" ];
        Env = [
          "FLEET_MANAGER_DATA_DIR=/data"
          "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
        ];
        Volumes = {
          "/data" = { };
        };
        WorkingDir = "/data";
        Labels = {
          "org.fedi.fedimintd.release" = fedimintdRelease;
          "org.opencontainers.image.title" = "fleet-manager";
          "org.opencontainers.image.description" =
            "Manifold Guardian daemon hosting Fedimint guardians for decentralized federations";
          "org.opencontainers.image.version" = pushGatewayVersion;
          "org.opencontainers.image.source" = "https://github.com/fedibtc/manifold";
          "org.opencontainers.image.licenses" = "MIT";
        };
      };
    };
  fleetManagerContainerImage = releaseImages.fleetManager;
  fleetManagerCiContainerImage =
    mkFleetManagerContainerImage pkgs ciRuntimeBins fleetManagerCiEntrypoint
      fleetManagerCiEntrypointStable;

  fleetManagerContainerLoad = pkgs.writeShellScriptBin "fleet-manager-container-load" ''
    set -euo pipefail
    if ! command -v docker >/dev/null 2>&1; then
      echo "docker is required to load ${fleetManagerContainerImage.imageName}:${fleetManagerContainerImage.imageTag}" >&2
      exit 127
    fi
    exec docker load -i ${fleetManagerContainerImage}
  '';

  leanProofs = pkgs.runCommand "lean-proofs" { nativeBuildInputs = [ pkgs.lean4 ]; } ''
    cp -r ${./lean} lean
    chmod -R u+w lean
    cd lean
    export HOME="$TMPDIR"
    lake build | tee build.log

    grep -q 'depends on axioms' build.log \
      || { echo "MG/Audit.lean produced no axiom report" >&2; exit 1; }
    ! grep -q 'sorryAx' build.log \
      || { echo "a headline theorem depends on sorryAx" >&2; exit 1; }

    cp build.log "$out"
  '';

  fleetManagerCliContract = pkgs.runCommand "fleet-manager-cli-contract" { } ''
    entrypoint=${./packages/fleet-manager/entrypoint.sh}

    grep -q 'fleet-manager serve' "$entrypoint" \
      || { echo "entrypoint.sh no longer invokes 'fleet-manager serve'" >&2; exit 1; }

    if ! help=$(${ciRuntimeBins}/bin/fleet-manager serve --help 2>&1); then
      echo "'fleet-manager serve --help' failed (is the 'serve' subcommand gone?):" >&2
      echo "$help" >&2
      exit 1
    fi

    for flag in $(grep -oE -- '--[a-z][a-z-]*' "$entrypoint" | sort -u); do
      printf '%s\n' "$help" | grep -q -- "$flag" \
        || { echo "entrypoint.sh passes '$flag' but 'fleet-manager serve --help' does not list it" >&2; exit 1; }
    done

    touch "$out"
  '';

  fleetManagerContainerImageCheck =
    pkgs.runCommand "fleet-manager-oci-image-check"
      {
        nativeBuildInputs = [
          pkgs.jq
          pkgs.gnutar
          pkgs.gzip
        ];
      }
      ''
        tmp=$(mktemp -d)
        tar -xzf ${fleetManagerCiContainerImage} -C "$tmp"
        config_path="$tmp/$(jq -r '.[0].Config' "$tmp/manifest.json")"

        entrypoint=$(jq -r '.config.Entrypoint[0]' "$config_path")

        test -x "$entrypoint" || { echo "configured entrypoint not executable: $entrypoint" >&2; exit 1; }
        test -x "${fleetManagerCiEntrypointStable}${fleetManagerEntrypointPath}" \
          || { echo "stable entrypoint path not executable" >&2; exit 1; }

        jq -e \
          --arg entrypoint "$entrypoint" \
          --arg release "${fedimintdRelease}" \
          '
            .config.Entrypoint == [$entrypoint]
            and .os == "linux"
            and (.config.Env | index("FLEET_MANAGER_DATA_DIR=/data"))
            and (.config.Env | any(startswith("SSL_CERT_FILE=")))
            and (.config.Volumes["/data"] == { })
            and (.config.WorkingDir == "/data")
            and (.config.Labels["org.fedi.fedimintd.release"] == $release)
            and (.config.Labels["org.opencontainers.image.source"] == "https://github.com/fedibtc/manifold")
            and (.config.Labels["org.opencontainers.image.licenses"] == "MIT")
          ' "$config_path" >/dev/null

        touch "$out"
      '';

  # Anti-drift: bind the Fedimint npins pin to its resolved revision,
  # the separate FEDIMINTD_VERSION_0_1 DKG identity, the package README,
  # and the OCI label.
  fleetManagerReleaseSync = pkgs.runCommand "fleet-manager-release-sync" { } ''
    release="${fedimintdRelease}"

    check() {
      grep -q -- "$2" "$1" \
        || { echo "release drift: $1 does not contain '$2' (release $release)" >&2; exit 1; }
    }

    check ${npinsSourcesFile} '"branch": "${fedimintSourceRef}"'
    check ${npinsSourcesFile} '"revision": "${fedimintSourceRev}"'
    check ${./crates/service-manifold-guardian/src/lib.rs} "FEDIMINTD_VERSION_0_1: &str = \"${fedimintdDkgVersion}\""
    check ${./crates/mg/bin/build.rs} "FEDIMINT_SOURCE_REV: &str = \"${fedimintSourceRev}\""
    check ${./packages/fleet-manager/README.md} "$release"
    check ${./packages/fleet-manager/README.md} "${fedimintSourceRev}"

    touch "$out"
  '';

  cloudFmanTelemetryMetricsInventory =
    pkgs.runCommand "cloud-fman-telemetry-metrics-inventory"
      {
        nativeBuildInputs = [
          pkgs.diffutils
          pkgs.gawk
          pkgs.perl
          pkgs.python3
          pkgs.ripgrep
        ];
      }
      ''
        set -euo pipefail

        manifest=${./docs/telemetry/fedimint-metrics-v0.13.1-fedi3.6.tsv}
        privacy_inventory=${./docs/telemetry/metrics-privacy-inventory.md}
        source=${fedimintSrc.outPath}
        stability_pool_source=${stabilityPoolPatched}
        fedi_social_source=${fediSrc}

        field() {
          ${pkgs.gawk}/bin/awk -F '\t' -v key="$1" '$1 == key { print $2 }' "$manifest"
        }
        require_exact() {
          actual=$(field "$1")
          test "$actual" = "$2" \
            || {
              echo "Fedimint metric manifest $1 is '$actual', expected '$2'" >&2
              exit 1
            }
        }

        require_exact release_tag "${fedimintdRelease}"
        require_exact metric_version "${fedimintdMetricVersion}"
        require_exact revision "${fedimintSourceRev}"
        grep -q -- '"branch": "${fedimintSourceRef}"' ${npinsSourcesFile}
        grep -q -- '"revision": "${fedimintSourceRev}"' ${npinsSourcesFile}
        grep -q -- $'producer\tfedimint\tfedibtc/fedimint\t${fedimintSourceRef}\t${fedimintSourceRev}' "$manifest"
        grep -q -- $'producer\tstability_pool\tfedibtc/stability-pool\t${stabilityPoolSourceRev}\t${stabilityPoolSourceRev}' "$manifest"
        grep -Fq -- "stability-pool-client = { git = \"https://github.com/fedibtc/stability-pool\", rev = \"${stabilityPoolSourceRev}\"" ${./Cargo.toml}
        grep -Fq -- "stability-pool-server = { git = \"https://github.com/fedibtc/stability-pool\", rev = \"${stabilityPoolSourceRev}\"" ${./Cargo.toml}
        grep -Fq -- "stability-pool-common = { git = \"https://github.com/fedibtc/stability-pool\", rev = \"${stabilityPoolSourceRev}\"" ${./Cargo.toml}
        if ${pkgs.ripgrep}/bin/rg -n 'github\.com/fedibtc/stability-pool' ${./crates} --glob Cargo.toml; then
          echo "crate manifests must inherit stability-pool dependencies from the workspace" >&2
          exit 1
        fi
        test -d "$stability_pool_source/crates/server"
        grep -q -- $'producer\tfedi_social\tfedixyz/fedi\t${fediSourceRev}\t${fediSourceRev}' "$manifest"
        grep -Fq -- "fedi-social-server = { git = \"https://github.com/fedixyz/fedi\", rev = \"${fediSourceRev}\"" ${./Cargo.toml}
        if ${pkgs.ripgrep}/bin/rg -n 'github\.com/fedixyz/fedi' ${./crates} --glob Cargo.toml; then
          echo "crate manifests must inherit fedi-social dependencies from the workspace" >&2
          exit 1
        fi
        test -d "$fedi_social_source/crates/modules/fedi-social/server"
        source_metric_version=$(
          ${pkgs.gawk}/bin/awk '
            /^\[workspace\.package\]$/ { in_workspace_package = 1; next }
            /^\[/ { in_workspace_package = 0 }
            in_workspace_package && /^version[[:space:]]*=/ {
              gsub(/^[^"]*"|".*$/, "")
              print
              exit
            }
          ' "$source/Cargo.toml"
        )
        test "$source_metric_version" = "${fedimintdMetricVersion}" \
          || {
            echo "fedimintd metric version is '$source_metric_version', expected '${fedimintdMetricVersion}'" >&2
            exit 1
          }

        cat > "$TMPDIR/runtime-closure.py" <<'PY'
        import pathlib
        import sys
        import tomllib

        source_root = pathlib.Path(sys.argv[1])
        with open(sys.argv[2], "rb") as lock_file:
            cargo_lock = tomllib.load(lock_file)
        revision = sys.argv[3]
        expected_source = None
        expected_dependency_source = f"git+{sys.argv[4]}?rev={revision}"
        with open(source_root / "Cargo.toml", "rb") as manifest_file:
            workspace_manifest = tomllib.load(manifest_file)
        workspace_dependencies = workspace_manifest.get("workspace", {}).get(
            "dependencies", {}
        )

        def resolved_dependency_name(
            dependency_key,
            dependency_spec,
            inherited_dependencies=workspace_dependencies,
        ):
            if (
                isinstance(dependency_spec, dict)
                and dependency_spec.get("workspace") is True
            ):
                if dependency_key not in inherited_dependencies:
                    raise SystemExit(
                        f"workspace dependency {dependency_key} is undefined"
                    )
                dependency_spec = inherited_dependencies[dependency_key]
            if isinstance(dependency_spec, dict):
                return dependency_spec.get("package", dependency_key)
            return dependency_key

        workspace_alias_fixture = tomllib.loads(
            """
            [workspace.dependencies]
            pool-common-alias = { package = "fedi-stability-pool-common", version = "0.1" }
            """
        )["workspace"]["dependencies"]
        assert (
            resolved_dependency_name(
                "pool-common-alias",
                {"workspace": True},
                workspace_alias_fixture,
            )
            == "fedi-stability-pool-common"
        )

        packages = {}
        for path in source_root.rglob("Cargo.toml"):
            with open(path, "rb") as manifest_file:
                manifest = tomllib.load(manifest_file)
            name = manifest.get("package", {}).get("name")
            if name is None:
                continue
            if name in packages:
                raise SystemExit(f"duplicate package name in source: {name}")
            packages[name] = (path, manifest)

        closure = set()
        pending = [sys.argv[5]]
        while pending:
            name = pending.pop()
            if name in closure:
                continue
            if name not in packages:
                raise SystemExit(
                    f"runtime package {name} is absent from the pinned source"
                )
            lock_packages = [
                package
                for package in cargo_lock["package"]
                if package["name"] == name
                and package.get("source") == expected_source
            ]
            if len(lock_packages) != 1:
                raise SystemExit(
                    f"{name} has {len(lock_packages)} lock entries at "
                    f"{expected_source}, expected one"
                )
            closure.add(name)
            _, manifest = packages[name]
            dependency_tables = [manifest.get("dependencies", {})]
            dependency_tables.extend(
                target.get("dependencies", {})
                for target in manifest.get("target", {}).values()
                if isinstance(target, dict)
            )
            expected_lock_edges = {
                entry
                for entry in lock_packages[0].get("dependencies", [])
                if entry.split(" ", 1)[0] in packages
                and (
                    " " not in entry
                    or entry.endswith(f" ({expected_dependency_source})")
                )
            }
            accounted_lock_edges = set()
            for dependencies in dependency_tables:
                for dependency_key, dependency_spec in dependencies.items():
                    dependency = resolved_dependency_name(
                        dependency_key,
                        dependency_spec,
                    )
                    if dependency in packages:
                        lock_dependencies = [
                            entry
                            for entry in lock_packages[0].get("dependencies", [])
                            if entry == dependency
                            or (
                                entry.startswith(f"{dependency} ")
                                and entry.endswith(
                                    f" ({expected_dependency_source})"
                                )
                            )
                        ]
                        if len(lock_dependencies) != 1:
                            raise SystemExit(
                                f"{name} does not select {dependency} from "
                                f"{expected_source}"
                            )
                        accounted_lock_edges.update(lock_dependencies)
                        pending.append(dependency)
            unexpected_lock_edges = expected_lock_edges - accounted_lock_edges
            if unexpected_lock_edges:
                raise SystemExit(
                    f"{name} has unaccounted same-source runtime edges: "
                    f"{sorted(unexpected_lock_edges)}"
                )

        for name in sorted(closure):
            path, _ = packages[name]
            print(f"{name}\t{path.parent.relative_to(source_root)}")
        PY

        check_runtime_closure() {
          producer="$1"
          source_root="$2"
          git_url="$3"
          revision="$4"
          root_package="$5"

          ${pkgs.python3}/bin/python3 "$TMPDIR/runtime-closure.py" \
            "$source_root" \
            ${./Cargo.lock} \
            "$revision" \
            "$git_url" \
            "$root_package" \
            > "$TMPDIR/$producer-closure"
          ${pkgs.gawk}/bin/awk -F '\t' -v producer="$producer" \
            '$1 == "package" && $2 == producer { print $3 "\t" $4 }' \
            "$manifest" \
            | sort -u > "$TMPDIR/expected-$producer-closure"
          ${pkgs.diffutils}/bin/diff -u \
            "$TMPDIR/expected-$producer-closure" \
            "$TMPDIR/$producer-closure"
        }
        check_runtime_closure stability_pool "$stability_pool_source" \
          https://github.com/fedibtc/stability-pool "${stabilityPoolSourceRev}" \
          fedi-stability-pool-server
        check_runtime_closure fedi_social "$fedi_social_source" \
          https://github.com/fedixyz/fedi "${fediSourceRev}" \
          fedi-social-server

        actual="$TMPDIR/actual"
        expected="$TMPDIR/expected"
        metric_source_paths() {
          producer="$1"
          root="$2"
          paths="$3"

          if ${pkgs.ripgrep}/bin/rg -l --glob '*.rs' \
            '(?:histogram_opts|opts)[[:space:]]*![[:space:]]*\(' "$root" \
            > "$paths"; then
            return 0
          else
            status=$?
          fi

          if test "$status" = 1; then
            return 0
          fi
          echo "metric source scan for $producer at $root failed with ripgrep status $status" >&2
          return "$status"
        }
        extract_metrics() {
          producer="$1"
          root="$2"
          paths=$(mktemp "$TMPDIR/$producer-metrics.XXXXXX")

          metric_source_paths "$producer" "$root" "$paths"
          sort -u "$paths" \
            | while IFS= read -r path; do
              ${pkgs.perl}/bin/perl -0777 -ne \
                '
                  my @invocations = /(?:histogram_opts|opts)\s*!\s*\(/g;
                  my @families = /(?:histogram_opts|opts)\s*!\s*\(\s*"([^"]+)"/g;
                  die "unparseable metric registration in $ARGV\n"
                    unless @invocations == @families;
                  print "$_\n" for @families;
                ' \
                "$path"
            done \
            | sed "s/$/\t$producer/"
        }
        if metric_source_paths fixture "$TMPDIR/missing-metric-source" \
          "$TMPDIR/missing-metric-source-paths" >/dev/null 2>&1; then
          echo "missing metric source fixture unexpectedly scanned successfully" >&2
          exit 1
        else
          test "$?" = 2 \
            || {
              echo "missing metric source fixture did not preserve ripgrep status 2" >&2
              exit 1
            }
        fi
        {
          extract_metrics fedimint "$source"
          while IFS=$'\t' read -r _ path; do
            extract_metrics stability_pool "$stability_pool_source/$path"
          done < "$TMPDIR/stability_pool-closure"
          while IFS=$'\t' read -r _ path; do
            extract_metrics fedi_social "$fedi_social_source/$path"
          done < "$TMPDIR/fedi_social-closure"
        } | sort -u > "$actual"
        ${pkgs.gawk}/bin/awk -F '\t' '$1 == "metric" { print $3 "\t" $4 }' "$manifest" \
          | sort -u > "$expected"
        ${pkgs.diffutils}/bin/diff -u "$expected" "$actual"

        ${pkgs.gawk}/bin/awk -F '\t' '
          /^#/ || NF == 0 { next }
          $1 == "release_tag" || $1 == "metric_version" || $1 == "revision" {
            if (NF != 2 || seen[$1]++) exit 1
            next
          }
          $1 == "producer" {
            if (NF != 5 || seen["producer:" $2]++) exit 1
            next
          }
          $1 == "package" {
            if (NF != 4 || !("producer:" $2 in seen) ||
                seen["package:" $2 ":" $3]++) exit 1
            next
          }
          $1 == "metric" {
            if (NF != 4 || ($2 != "admit" && $2 != "deny") ||
                !("producer:" $4 in seen) || seen["metric:" $3]++) exit 1
            next
          }
          { exit 1 }
          END {
            if (!seen["release_tag"] || !seen["metric_version"] || !seen["revision"]) exit 1
          }
        ' "$manifest" \
          || { echo "invalid or ambiguous metric manifest schema" >&2; exit 1; }

        while IFS=$'\t' read -r kind disposition family producer; do
          test "$kind" = metric || continue
          grep -Fq -- "\`$family\`" "$privacy_inventory" \
            || {
              echo "privacy inventory omits reviewed $disposition family: $family" >&2
              exit 1
            }
        done < "$manifest"

        touch "$out"
      '';

  mkPushGatewayContainerImage =
    imagePkgs: pushGateway:
    imagePkgs.dockerTools.buildLayeredImage {
      name = "fedi-decentralized-push-gateway";
      tag = pushGatewayVersion;
      contents = [
        pushGateway
        cacert
        imagePkgs.fakeNss
      ];
      fakeRootCommands = ''
        mkdir -p var/lib/push-gateway run/secrets
        chown 65534:65534 var/lib/push-gateway
        chmod 0750 var/lib/push-gateway
      '';
      config = {
        Entrypoint = [ "${pushGateway}/bin/fedi-decentralized-push-gateway" ];
        Cmd = [ ];
        Env = [
          "PUSH_GATEWAY_BIND=0.0.0.0:3000"
          "PUSH_GATEWAY_DATABASE_URL=sqlite:///var/lib/push-gateway/push.sqlite?mode=rwc"
          "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
          "NIX_SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
        ];
        User = "65534:65534";
        WorkingDir = "/var/lib/push-gateway";
        Volumes = {
          "/var/lib/push-gateway" = { };
          "/run/secrets" = { };
        };
        ExposedPorts = {
          "3000/tcp" = { };
          "9100/tcp" = { };
        };
        StopSignal = "SIGTERM";
        Labels = {
          "org.opencontainers.image.title" = "fedi-decentralized-push-gateway";
          "org.opencontainers.image.description" =
            "Webhook-to-mobile-push gateway for decentralized federations";
          "org.opencontainers.image.version" = pushGatewayVersion;
          "org.opencontainers.image.source" = "https://github.com/fedibtc/manifold";
          "org.opencontainers.image.licenses" = "MIT";
        };
      };
    };
  pushGatewayContainerImage = releaseImages.pushGateway;
  pushGatewayCiContainerImage = mkPushGatewayContainerImage pkgs ciRuntimeBins;

  pushGatewayContainerLoad = pkgs.writeShellScriptBin "push-gateway-container-load" ''
    set -euo pipefail
    if ! command -v docker >/dev/null 2>&1; then
      echo "docker is required to load ${pushGatewayContainerImage.imageName}:${pushGatewayContainerImage.imageTag}" >&2
      exit 127
    fi
    exec docker load -i ${pushGatewayContainerImage}
  '';

  pushGatewayContainerImageCheck =
    pkgs.runCommand "push-gateway-oci-image-check"
      {
        nativeBuildInputs = [
          pkgs.jq
          pkgs.gnutar
          pkgs.gzip
        ];
      }
      ''
        tmp=$(mktemp -d)
        tar -xzf ${pushGatewayCiContainerImage} -C "$tmp"
        config_path="$tmp/$(jq -r '.[0].Config' "$tmp/manifest.json")"

        jq -e \
          --arg entrypoint "${ciRuntimeBins}/bin/fedi-decentralized-push-gateway" \
          --arg version "${pushGatewayVersion}" \
          '
            .config.Entrypoint == [$entrypoint]
            and .config.Cmd == []
            and .os == "linux"
            and .config.User == "65534:65534"
            and .config.WorkingDir == "/var/lib/push-gateway"
            and .config.StopSignal == "SIGTERM"
            and (.config.Env | index("PUSH_GATEWAY_BIND=0.0.0.0:3000"))
            and (.config.Env | index("PUSH_GATEWAY_DATABASE_URL=sqlite:///var/lib/push-gateway/push.sqlite?mode=rwc"))
            and (.config.Env | any(startswith("SSL_CERT_FILE=")))
            and (.config.Env | any(startswith("NIX_SSL_CERT_FILE=")))
            and ((.config.Env // []) | all(test("(?i)(SECRET|TOKEN|PASSWORD|APP_ID|FCM_SERVICE_ACCOUNT|FIREBASE_CREDENTIALS)") | not))
            and (.config.Volumes["/var/lib/push-gateway"] == {})
            and (.config.Volumes["/run/secrets"] == {})
            and (.config.ExposedPorts["3000/tcp"] == {})
            and (.config.ExposedPorts["9100/tcp"] == {})
            and (.config.Labels["org.opencontainers.image.title"] == "fedi-decentralized-push-gateway")
            and (.config.Labels["org.opencontainers.image.description"] == "Webhook-to-mobile-push gateway for decentralized federations")
            and (.config.Labels["org.opencontainers.image.version"] == $version)
            and (.config.Labels["org.opencontainers.image.source"] == "https://github.com/fedibtc/manifold")
            and (.config.Labels["org.opencontainers.image.licenses"] == "MIT")
          ' "$config_path" >/dev/null

        touch "$out"
      '';

  operatorUiSrc = pkgs.lib.cleanSourceWith {
    src = ./operator-ui;
    filter =
      path: type:
      let
        baseName = builtins.baseNameOf path;
      in
      !(
        type == "directory"
        && builtins.elem baseName [
          "node_modules"
          "dist"
          ".vite"
          ".turbo"
          "coverage"
          "playwright-report"
          "test-results"
        ]
      );
  };
  operatorUiLockDigest = builtins.hashFile "sha256" ./operator-ui/pnpm-lock.yaml;
  operatorUiDeps = pkgs.fetchPnpmDeps {
    pname = "operator-ui-${operatorUiLockDigest}";
    version = pushGatewayVersion;
    src = operatorUiSrc;
    pnpm = pkgs.pnpm;
    fetcherVersion = 4;
    hash = "sha256-Df5zOd7WfkP7yG8jidGUd0MTg/JQMUhpj3Z2FdNdfgo=";
  };

  operatorUi = pkgs.stdenv.mkDerivation {
    pname = "operator-ui";
    version = pushGatewayVersion;
    src = operatorUiSrc;
    nativeBuildInputs = [
      pkgs.nodejs_22
      pkgs.pnpm
      pkgs.pnpmConfigHook
    ];
    pnpmDeps = operatorUiDeps;
    env = {
      CI = "true";
      MG_OPERATOR_UI_VERSION = pushGatewayVersion;
    };
    buildPhase = ''
      runHook preBuild
      pnpm build
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      mkdir -p "$out/srv"
      cp -r apps/manifold-guardian/dist "$out/srv/mg"
      cp -r apps/liquidity-provider/dist "$out/srv/flip"
      runHook postInstall
    '';
  };

  releaseImagesFor =
    imagePkgs: bins:
    let
      fleetManagerEntrypoint = mkFleetManagerEntrypoint imagePkgs bins.fleetManager;
    in
    {
      fleetManager = mkFleetManagerContainerImage imagePkgs bins.fleetManager fleetManagerEntrypoint (
        mkFleetManagerEntrypointStable fleetManagerEntrypoint
      );
      liquidityManager = mkLiquidityManagerDockerImage imagePkgs bins.liquidityManagerDaemon;
      cloudFmanTelemetry = mkCloudFmanTelemetryContainerImage imagePkgs bins.cloudFmanTelemetry;
      pushGateway = mkPushGatewayContainerImage imagePkgs bins.pushGateway;
    };
  releaseImages = releaseImagesFor pkgs multiBuild;

  mkReleaseContainerImages =
    images:
    pkgs.linkFarm "release-container-images" [
      {
        name = "fleet-manager-image";
        path = images.fleetManager;
      }
      {
        name = "liquidity-manager-image";
        path = images.liquidityManager;
      }
      {
        name = "cloud-fman-telemetry-image";
        path = images.cloudFmanTelemetry;
      }
      {
        name = "push-gateway-image";
        path = images.pushGateway;
      }
    ];
  releaseContainerImages = mkReleaseContainerImages releaseImages;

  releaseContainerImagesAarch64Linux = mkReleaseContainerImages (
    releaseImagesFor pkgs.pkgsCross.aarch64-multiplatform multiBuild.aarch64-linux.release
  );
in
{
  inherit
    sources
    stabilityPoolPatched
    linkExternalDeps
    mkLinkExternalDeps
    linkProjectSkills
    ;

  packages = {
    inherit treefmt;
    cloud-fman-telemetry = multiBuild.cloudFmanTelemetry;
    push-gateway = multiBuild.pushGateway;
    fleet-manager = multiBuild.fleetManager;
    fman-cli = multiBuild.fleetManager;
    defe = multiBuild.defe;
    manifold-test-issuer = multiBuild.manifoldTestIssuer;
    fa-cli = multiBuild.faCli;
    setup-payment-publisher = multiBuild.setupPaymentPublisher;
    fedimintd = fleetManagerFedimintd;
    fedimint-cli = fedimint.packages.${system}.fedimint-cli;
    fedimint-load-test-tool = fedimint.packages.${system}.fedimint-load-test-tool;
    default = multiBuild.${projectName};
    liquidityManagerDaemon = multiBuild.liquidityManagerDaemon;
    operator-ui = operatorUi;
  }
  // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    cloud-fman-telemetry-oci-image = cloudFmanTelemetryContainerImage;
    push-gateway-oci-image = pushGatewayContainerImage;
    fleet-manager-oci-image = fleetManagerContainerImage;
    release-container-images = releaseContainerImages;
    inherit liquidityManagerDockerImage;
  }
  // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
    release-container-images-aarch64-linux = releaseContainerImagesAarch64Linux;
  };

  apps = {
    push-gateway = {
      type = "app";
      program = "${multiBuild.pushGateway}/bin/fedi-decentralized-push-gateway";
    };
    setup-payment-publisher = {
      type = "app";
      program = "${multiBuild.setupPaymentPublisher}/bin/setup-payment-publisher";
    };
  }
  // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    push-gateway-container-load = {
      type = "app";
      program = "${pushGatewayContainerLoad}/bin/push-gateway-container-load";
    };
    cloud-fman-telemetry-container-load = {
      type = "app";
      program = "${pkgs.writeShellScript "cloud-fman-telemetry-container-load" ''
        set -euo pipefail
        if ! command -v docker >/dev/null 2>&1; then
          echo "docker is required" >&2
          exit 127
        fi
        exec docker load -i ${cloudFmanTelemetryContainerImage}
      ''}";
    };
    fleet-manager-container-load = {
      type = "app";
      program = "${fleetManagerContainerLoad}/bin/fleet-manager-container-load";
    };
  };

  ci = {
    inherit (multiBuild.ci)
      clippy
      tests
      cargoFmt
      cargoDependencyHygiene
      ;
    inherit
      cloudFmanTelemetryCliContract
      cloudFmanTelemetryMetricsInventory
      fleetManagerCliContract
      fleetManagerReleaseSync
      leanProofs
      ;
  }
  // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    inherit (multiBuild.ci) defeEnvSupervisorTests;
    cloudFmanTelemetryOciImage = cloudFmanTelemetryContainerImageCheck;
    pushGatewayOciImage = pushGatewayContainerImageCheck;
    fleetManagerOciImage = fleetManagerContainerImageCheck;
    liquidityManagerOciImage = liquidityManagerContainerImageCheck;
  };

  legacyPackages = multiBuild;

  devShells = flakeboxLib.mkShells {
    packages = [
      linkExternalDeps
      pkgs.pkg-config
      pkgs.cargo-nextest
      pkgs.cargo-watch
      pkgs.nodejs_22
      pkgs.pnpm
      pkgs.cmake
      pkgs.lean4
      pkgs.nostr-rs-relay
      pkgs.bitcoind
      fedimint.packages.${system}.gatewayd
      fedimint.packages.${system}.gateway-cli
      fedimint.packages.${system}.fedimintd
      fedimint.packages.${system}.fedimint-cli
      fedimint.packages.${system}.fedimint-load-test-tool
      fedimintPkgs.esplora-electrs
      pkgs.sqlx-cli
      pkgs.systemfd
      pkgs.taplo
    ];
    shellHook = ''
      if [ -f "$FLAKEBOX_PROJECT_ROOT_DIR/manifold/Cargo.toml" ]; then
        _manifold_root="$FLAKEBOX_PROJECT_ROOT_DIR/manifold"
      else
        _manifold_root="$FLAKEBOX_PROJECT_ROOT_DIR"
      fi
      ${linkExternalDeps}/bin/link-external-deps "$_manifold_root"

      ${linkProjectSkills}/bin/link-project-skills "$_manifold_root"

      export DEFE_SOCKET="$PWD/.defe.sock"
      export DEV_DEFE_SOCKET_PATH="$DEFE_SOCKET"

      # SP-enabled fedimintd for the live stability-pool E2E. It shares the
      # binary name `fedimintd` with the base build, so it is passed by env
      # var rather than added to PATH.
      export FLIP_E2E_SP_FEDIMINTD_BIN=${fediFedimintd}/bin/fedimintd
    '';
  };
}
