{
  # Builds package.nix and installs it on NixOS through nixosModules.default.
  # Each release publishes this directory as lamco-rdp-server-nix-VERSION.tar.gz,
  # with source.nix naming that release; see README.md here.
  #   nix build        (BUSL-1.1 is unfree; allowUnfree is set below)
  description = "lamco-rdp-server (BUSL-1.1) for Nix and NixOS";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        config.allowUnfree = true;
      };
    in
    {
      packages.${system}.default = pkgs.callPackage ./package.nix { };

      nixosModules.default =
        {
          config,
          lib,
          ...
        }:
        let
          cfg = config.programs.lamco-rdp-server;
        in
        {
          options.programs.lamco-rdp-server = {
            enable = lib.mkEnableOption "lamco-rdp-server, the Wayland RDP server";
            package = lib.mkOption {
              type = lib.types.package;
              # Built with this flake's nixpkgs, not the system's: the server
              # needs a newer Rust than a stable NixOS release may carry.
              default = self.packages.${system}.default;
              defaultText = lib.literalExpression "lamco-rdp-server.packages.x86_64-linux.default";
              description = "The lamco-rdp-server package (BUSL-1.1).";
            };
            autoStart = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Start the server with every user's graphical session.";
            };
            openFirewall = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Open the RDP port, 3389, for TCP and UDP.";
            };
          };

          config = lib.mkIf cfg.enable {
            environment.systemPackages = [ cfg.package ];
            services.dbus.packages = [ cfg.package ];
            systemd.packages = [ cfg.package ];

            # NixOS builds /etc/pam.d from this option, so the package can't ship
            # the PAM service that auth_method = "pam" (the default) needs.
            # Without it PAM applies the "other" service, which denies every login.
            security.pam.services.lamco-rdp-server = { };

            # A link from the session's target, and no declaration of the service itself:
            # NixOS gives a declared service a drop-in with a minimal PATH, and the server
            # then can't find fusermount3 (in /run/wrappers/bin) for clipboard file transfer.
            systemd.user.targets.graphical-session.wants = lib.mkIf cfg.autoStart [
              "app-io.lamco.rdp-server.service"
            ];

            networking.firewall = lib.mkIf cfg.openFirewall {
              allowedTCPPorts = [ 3389 ];
              allowedUDPPorts = [ 3389 ];
            };
          };
        };
    };
}
