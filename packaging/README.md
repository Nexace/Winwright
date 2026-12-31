# Packaging

## winget

Every release attaches `winget-manifests.zip`: the three multi-file manifests in
[winget](winget) (schema 1.6.0) with `{VERSION}`, `{SHA256_X64}`, and `{SHA256_ARM64}` filled in
for both `x64` and `arm64`.

The latest published release is **1.1.2**. As of 2026-12-31, `Nexace.Winwright` is not in
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) yet.

To submit a release (for example `1.1.2`) to winget-pkgs:

1. Download `winget-manifests.zip` from the GitHub Release and extract its three YAML files into
   a local folder (e.g. `manifests/n/Nexace/Winwright/1.1.2/`).
2. Validate the manifests locally on Windows:

   ```powershell
   winget validate manifests\n\Nexace\Winwright\1.1.2
   ```

3. Submit via either method:
   - **wingetcreate**: `wingetcreate submit manifests\n\Nexace\Winwright\1.1.2`
   - **Manual PR**: fork `microsoft/winget-pkgs`, copy the three files to
     `manifests/n/Nexace/Winwright/1.1.2/`, commit on a branch, and open a pull request.

## Code signing

Unsigned downloads make Windows SmartScreen warn "unknown publisher". The release workflow
includes a gated [SignPath Foundation](https://signpath.org/) step that runs automatically once
configured, **before** hashing and zipping. See [../docs/SIGNING.md](../docs/SIGNING.md).
