# Nix and NixOS

`package.nix` builds lamco-rdp-server from its release tarball, and `flake.nix`
wraps it with a NixOS module. The package isn't in nixpkgs. Each release
publishes this directory as `lamco-rdp-server-nix-VERSION.tar.gz`, on the
GitHub release and on lamco.ai, with `source.nix` naming that release's
tarball and its hash.

lamco-rdp-server is licensed under the Business Source License 1.1, which
nixpkgs counts as unfree. The flake builds its own package with unfree packages
allowed, so your system's `allowUnfree` setting doesn't have to change.

## NixOS, with flakes

```nix
{
  inputs.lamco-rdp-server.url =
    "https://github.com/lamco-admin/lamco-rdp-server/releases/download/vVERSION/lamco-rdp-server-nix-VERSION.tar.gz";

  outputs = { nixpkgs, lamco-rdp-server, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        lamco-rdp-server.nixosModules.default
        {
          programs.lamco-rdp-server = {
            enable = true;
            openFirewall = true; # TCP and UDP 3389
            autoStart = true;    # with every user's graphical session
          };
        }
      ];
    };
  };
}
```

## NixOS, without flakes

In a file imported from `configuration.nix`:

```nix
{ ... }:
let
  lamco-rdp-server = builtins.getFlake
    "https://github.com/lamco-admin/lamco-rdp-server/releases/download/vVERSION/lamco-rdp-server-nix-VERSION.tar.gz";
in
{
  imports = [ lamco-rdp-server.nixosModules.default ];
  programs.lamco-rdp-server.enable = true;
}
```

`builtins.getFlake` needs the `flakes` feature for the evaluation:
`nixos-rebuild switch --option experimental-features "nix-command flakes"`.

## What the module does

| Option | Default | Effect |
|---|---|---|
| `enable` | `false` | Installs the server and its GUI, the user service and its socket, the D-Bus service and the polkit policy, and declares the PAM service the server signs clients in with |
| `autoStart` | `false` | Starts `app-io.lamco.rdp-server.service` with every user's graphical session |
| `openFirewall` | `false` | Opens port 3389 for TCP and UDP |
| `package` | the flake's build | The package to install |

Without `autoStart`, start it for one user with
`systemctl --user enable --now app-io.lamco.rdp-server.service`.

The PAM service has to come from the module. NixOS generates `/etc/pam.d`, so
a package can't put a file there, and without one PAM refuses every sign-in.

## Other distributions with Nix

```
nix build "https://github.com/lamco-admin/lamco-rdp-server/releases/download/vVERSION/lamco-rdp-server-nix-VERSION.tar.gz"
./result/bin/lamco-rdp-server --version
```

That gives the binaries only. The PAM service, the user service and the
firewall are the host distribution's to set up; the distribution's own package
is the better choice where one exists.

## Building

The build compiles about 940 vendored crates and links with thin LTO. Give it
8 GB of memory. It uses the nixpkgs revision in `flake.lock`, not the system's:
the server needs Rust 1.95 or newer, which a stable NixOS release may not have.

OpenH264, for software H.264, comes from nixpkgs and is on the server's
library path by default. VA-API hardware encoding uses the system's drivers.
