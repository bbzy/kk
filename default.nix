{
  lib,
  stdenv,
  rustPlatform,
  gitRev ? null,
  git,
  gnupg,
  installShellFiles,
  mold,
  openssh,
}: let
  packageVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
  filterSrc = src: regexes:
    lib.cleanSourceWith {
      inherit src;
      filter = path: type: let
        relPath = lib.removePrefix (toString src + "/") (toString path);
      in
        lib.all (re: builtins.match re relPath == null) regexes;
    };
in
  rustPlatform.buildRustPackage {
    pname = "kk";
    version = "${packageVersion}-unstable-${
      if gitRev != null
      then gitRev
      else "dirty"
    }";

    cargoBuildFlags = ["--bin" "kk"]; # don't build and install the fake editors
    useNextest = true;
    cargoTestFlags = ["--profile" "ci"];
    src = filterSrc ./. [
      ".*\\.nix$"
      "^.jj/"
      "^flake\\.lock$"
      "^target/"
    ];

    cargoLock.lockFile = ./Cargo.lock;
    nativeBuildInputs =
      [
        installShellFiles
      ]
      ++ lib.optionals stdenv.hostPlatform.isLinux [
        mold
      ];
    buildInputs = [];
    nativeCheckInputs = [
      # for signing tests
      gnupg
      openssh

      # for git subprocess test
      git
    ];

    env = {
      RUST_BACKTRACE = 1;
      CARGO_INCREMENTAL = "0"; # https://github.com/rust-lang/rust/issues/139110
      RUSTFLAGS = lib.optionalString stdenv.hostPlatform.isLinux "-C link-arg=-fuse-ld=mold";
      NIX_KK_GIT_HASH = gitRev;
    };

    postInstall = ''
      $out/bin/kk util install-man-pages man
      installManPage ./man/man1/*

      installShellCompletion --cmd kk \
        --bash <(COMPLETE=bash $out/bin/kk) \
        --fish <(COMPLETE=fish $out/bin/kk) \
        --zsh <(COMPLETE=zsh $out/bin/kk)
    '';

    meta = {
      description = "Git-compatible DVCS that is both simple and powerful";
      homepage = "https://github.com/jj-vcs/jj";
      license = lib.licenses.asl20;
      mainProgram = "kk";
    };
  }
