# Vendor Patches

Patches applied to vendored dependencies during tarball creation.
Each patch has a header documenting its purpose and removal criteria.

These patches are applied automatically by `create-vendor-tarball.sh`
after `cargo vendor` and before creating the tarball.

## Active Patches

None currently.

## Removed Patches

| Patch | Removed | Reason |
|-------|---------|--------|
| `cros-libva-vp9-default.patch` | 2026-09-07 | Upstream `chromeos/cros-libva` merged the real fix (PR #37, 2026-09-01) before we did; `Cargo.toml` now git-pins past that commit instead of crates.io 0.0.13, so `cargo vendor` pulls in already-fixed source. Move back to a crates.io version once upstream cuts a release. |
| `ironrdp-graphics-cast-signed.patch` | 2026-02-23 | MSRV raised to 1.88; all targets have cast_signed() |

## Adding a New Patch

1. Create the `.patch` file with the header block (see existing patches for format)
2. The `Target:` header line specifies the file path relative to the build directory
3. `create-vendor-tarball.sh` applies all `.patch` files automatically
4. After adding, test with a fresh vendor tarball build
