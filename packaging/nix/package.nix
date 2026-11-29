{
  lib,
  rustPlatform,
  fetchurl,
  pkg-config,
  cmake,
  nasm,
  makeWrapper,
  pipewire,
  libva,
  libxkbcommon,
  wayland,
  libei,
  dbus,
  fuse3,
  pam,
  openssl,
  vulkan-loader,
  libGL,
  libgbm,
  openh264,
}:

let
  source = import ./source.nix;
in
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "lamco-rdp-server";
  inherit (source) version;

  src = fetchurl {
    url = "https://github.com/lamco-admin/lamco-rdp-server/releases/download/v${finalAttrs.version}/lamco-rdp-server-${finalAttrs.version}.tar.xz";
    inherit (source) hash;
  };

  __structuredAttrs = true;

  # The release tarball vendors every crate (vendor/ + .cargo/config.toml), so
  # build fully offline from it rather than re-fetching with a cargoHash.
  cargoVendorDir = "vendor";

  nativeBuildInputs = [
    pkg-config
    cmake
    nasm
    makeWrapper
    rustPlatform.bindgenHook # sets LIBCLANG_PATH for bindgen-using -sys crates
  ];

  buildInputs = [
    pipewire
    libva
    libxkbcommon
    wayland
    libei
    dbus
    fuse3
    pam
    openssl
    vulkan-loader
    libGL
    libgbm
  ];

  # The feature set every distribution package builds: the defaults plus the three GPU encoders.
  buildNoDefaultFeatures = true;
  buildFeatures = [
    "pam-auth"
    "h264"
    "vaapi"
    "nvenc"
    "vulkan-video"
    "opus-libopus"
    "gui"
    "wayland"
    "libei"
    "wl-clipboard"
    "portal-generic"
    "metrics-server"
  ];

  # Fat LTO peaks near 10 GB of memory at link time; thin LTO links in about 4 GB.
  env = {
    CARGO_PROFILE_RELEASE_LTO = "thin";
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "4";
  };

  # nixpkgs' cargo hook asks aws-lc-sys for a system AWS-LC. Build the vendored
  # one instead, as every other distribution's package does: the bindings in
  # the tarball are for that exact version.
  preBuild = ''
    export AWS_LC_SYS_USE_SYSTEM=0
  '';

  # Tests need a live Wayland session; skip them in the sandbox.
  doCheck = false;

  postInstall = ''
    install -Dm644 packaging/systemd/app-io.lamco.rdp-server.service \
      "$out/lib/systemd/user/app-io.lamco.rdp-server.service"
    install -Dm644 packaging/systemd/app-io.lamco.rdp-server.socket \
      "$out/lib/systemd/user/app-io.lamco.rdp-server.socket"
    install -Dm644 packaging/dbus/io.lamco.RdpServer.service \
      "$out/share/dbus-1/services/io.lamco.RdpServer.service"
    # Both name the binary by its path on other distributions.
    substituteInPlace \
      "$out/lib/systemd/user/app-io.lamco.rdp-server.service" \
      "$out/share/dbus-1/services/io.lamco.RdpServer.service" \
      --replace-fail /usr/bin/lamco-rdp-server "$out/bin/lamco-rdp-server"
    install -Dm644 packaging/dbus/io.lamco.RdpServer.System.conf \
      "$out/share/dbus-1/system.d/io.lamco.RdpServer.System.conf"
    install -Dm644 packaging/polkit/io.lamco.RdpServer.policy \
      "$out/share/polkit-1/actions/io.lamco.RdpServer.policy"
    install -Dm644 data/io.lamco.rdp-server.desktop \
      "$out/share/applications/io.lamco.rdp-server.desktop"
    install -Dm644 data/io.lamco.rdp-server.metainfo.xml \
      "$out/share/metainfo/io.lamco.rdp-server.metainfo.xml"
    install -Dm644 data/icons/io.lamco.rdp-server.svg \
      "$out/share/icons/hicolor/scalable/apps/io.lamco.rdp-server.svg"
    for s in 32 48 64 128 256; do
      install -Dm644 "data/icons/io.lamco.rdp-server-$s.png" \
        "$out/share/icons/hicolor/''${s}x''${s}/apps/io.lamco.rdp-server.png"
    done
  '';

  # wgpu's Vulkan and GL loaders are dlopen'd at run time, and the server finds
  # OpenH264 by scanning the library path, so put all of them on it. NVIDIA's
  # libraries for NVENC are in the driver's directory on NixOS.
  postFixup = ''
    for bin in lamco-rdp-server lamco-rdp-server-gui; do
      wrapProgram "$out/bin/$bin" \
        --prefix LD_LIBRARY_PATH : "${
          lib.makeLibraryPath [
            vulkan-loader
            libGL
            wayland
            libxkbcommon
            openh264
          ]
        }" \
        --suffix LD_LIBRARY_PATH : /run/opengl-driver/lib
    done
  '';

  meta = {
    description = "Native Wayland RDP server for GNOME, KDE, Sway and Hyprland (H.264, VA-API)";
    homepage = "https://lamco.ai/";
    changelog = "https://github.com/lamco-admin/lamco-rdp-server/releases/tag/v${finalAttrs.version}";
    # BUSL-1.1 is source-available and freely redistributable but not FOSS; users
    # must set allowUnfree. Converts to Apache-2.0 on the change date.
    license = lib.licenses.unfreeRedistributable;
    sourceProvenance = [ lib.sourceTypes.fromSource ];
    maintainers = [ ];
    platforms = lib.platforms.linux;
    mainProgram = "lamco-rdp-server";
  };
})
