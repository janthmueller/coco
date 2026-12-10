{
  pkgs,
  coco,
}:
let
  codexVersion = "0.175.0";
  artifact = "codex-x86_64-unknown-linux-musl";
  archive = pkgs.fetchurl {
    url = "https://github.com/openai/codex/releases/download/rust-v${codexVersion}/${artifact}.tar.gz";
    hash = "sha256-ntIRC08KJ5L6p+5aa+wsVsFCBEcK/73vDwPEwYQpnEI=";
  };
  codex =
    pkgs.runCommand "codex-move-fixture-${codexVersion}"
      {
        nativeBuildInputs = [
          pkgs.gnutar
          pkgs.gzip
        ];
      }
      ''
        tar -xzf ${archive} -- ${artifact}
        install -Dm0755 ${artifact} "$out/bin/codex"
      '';

  user = "move-fixture";
  uid = 2081;
  userHome = "/home/${user}";
  home =
    role:
    let
      state = "/var/lib/coco-move-${role}";
      isSource = role == "source";
      env = pkgs.writeShellScript "coco-move-${role}-env" ''
        exec ${pkgs.coreutils}/bin/env -i \
          HOME=${userHome} USER=${user} LOGNAME=${user} \
          PATH=${state}/bin:/run/current-system/sw/bin \
          XDG_RUNTIME_DIR=/run/user/${toString uid} \
          DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${toString uid}/bus \
          LC_ALL=C.UTF-8 TERM=xterm-256color NO_COLOR=1 \
          GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
          CODEX_HOME=${state}/codex COCO_CODEX_BINARY=${codex}/bin/codex \
          COCO_DATA_DIR=${state}/data COCO_DATABASE_PATH=${state}/data/coco.db \
          COCO_SOCKET_PATH=${state}/cocod.sock COCO_WORKTREES_DIR=${state}/worktrees \
          COCO_CODEX_ENDPOINT_PATH=${state}/endpoint.json COCO_CODEX_TOKEN_PATH=${state}/capability \
          COCO_EXPERIMENTAL_WORKSPACE_HANDOFF=1 \
          COCO_EXPERIMENTAL_WORKSPACE_MOVE_${if isSource then "SOURCE" else "TARGET"}=1 \
          COCO_WORKSPACE_EXECUTION=${if isSource then "exec-server" else "shared"} \
          ${pkgs.lib.optionalString isSource "COCO_WORKSPACE_CONTAINMENT=systemd"} "$@"
      '';
      envCoco = pkgs.writeShellScript "coco-move-${role}-cli" ''
        exec ${env} env "SSH_ORIGINAL_COMMAND=''${SSH_ORIGINAL_COMMAND-}" ${coco}/bin/coco "$@"
      '';
    in
    {
      environment.etc."coco-move-fixture/env".source = env;
      environment.etc."coco-move-fixture/coco".source = envCoco;
      systemd.user.services.coco-move-provider = {
        serviceConfig.ExecStart = "${env} ${pkgs.python3}/bin/python3 -u ${./provider.py} ${role}";
      };
      systemd.user.services.coco-move-daemon = {
        after = [ "coco-move-provider.service" ];
        requires = [ "coco-move-provider.service" ];
        # Allow bounded start retries on a slow emulated guest without
        # changing CoCo's App Server deadline. The proof checks the new PID.
        unitConfig = {
          StartLimitBurst = 3;
          StartLimitIntervalSec = 90;
        };
        serviceConfig = {
          ExecStart = "${env} ${coco}/bin/cocod";
          Restart = "on-failure";
          RestartSec = "2s";
        };
      };
    };
in
pkgs.testers.runNixOSTest {
  name = "coco-move-proof";
  requiredFeatures.kvm = false;
  globalTimeout = 12 * 60;

  defaults = {
    virtualisation = {
      cores = 1;
      memorySize = 1280;
      diskSize = 1536;
      restrictNetwork = true;
    };
    users.users.${user} = {
      inherit uid;
      isNormalUser = true;
      home = userHome;
      linger = true;
      # No usable password. The receiver permits only ephemeral SSH keys.
      hashedPassword = "!";
    };
    systemd.slices."user-${toString uid}".sliceConfig.TasksMax = 192;
    environment.systemPackages = [
      coco
      codex
      pkgs.git
      pkgs.openssh
      pkgs.python3
      pkgs.tmux
    ];
  };

  nodes.sender = home "source";
  nodes.receiver = {
    imports = [ (home "target") ];
    services.openssh = {
      enable = true;
      settings = {
        AllowUsers = [ user ];
        PasswordAuthentication = false;
        KbdInteractiveAuthentication = false;
        PermitRootLogin = "no";
        DisableForwarding = true;
      };
    };
  };

  testScript =
    builtins.replaceStrings [ "@CODEX_VERSION@" "@COCO_VERSION@" ] [ codexVersion coco.version ]
      (builtins.readFile ./test.py);
}
