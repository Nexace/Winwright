# Code Signing with SignPath Foundation

Unsigned Windows executables trigger SmartScreen's "unknown publisher" warning. Winwright's
release workflow is prepared for free open-source code signing through the
[SignPath Foundation](https://signpath.org/).

## Eligibility and application

The SignPath Foundation provides free Authenticode signing for qualifying open-source projects:

1. The repository must be **public** on GitHub under an OSI-approved license (Winwright is dual
   licensed `MIT OR Apache-2.0`).
2. Builds must come from reproducible CI workflows in GitHub Actions (`.github/workflows/release.yml`).
3. Releases must clearly describe what is being signed and follow SignPath's security policies
   (code review / protected release branch, least-privilege tokens).
4. Submit an application at <https://signpath.org/terms/> with:
   - Repository URL (`https://github.com/Nexace/Winwright`)
   - License (`MIT OR Apache-2.0`)
   - Build workflow (`.github/workflows/release.yml`)
   - Maintainer contact details

## SignPath configuration

Once approved in SignPath:

1. **Create a project** (e.g. slug `winwright`).
2. **Add artifact configuration** matching the uploaded GitHub Actions artifacts:
   - `winwright-unsigned-x64` (`winwright.exe`)
   - `winwright-unsigned-arm64` (`winwright.exe`)
3. **Create a signing policy** (e.g. slug `release-signing`):
   - Triggered only from GitHub Actions tag builds (`v*`)
   - Optional manual approver gate for releases
4. **Configure GitHub repository settings** (Settings -> Secrets and variables -> Actions):
   - Secret: `SIGNPATH_API_TOKEN`
   - Variable: `SIGNPATH_ORGANIZATION_ID`
   - Variable: `SIGNPATH_PROJECT_SLUG`
   - Variable: `SIGNPATH_SIGNING_POLICY_SLUG`

## How `.github/workflows/release.yml` uses it

The release workflow checks whether all four values above are present:

- **When not configured** (current default): signing steps are skipped and unsigned `x64` and
  `arm64` binaries are packaged and released as before.
- **When configured**:
  1. Both `stage/x64/winwright.exe` and `stage/arm64/winwright.exe` are uploaded as short-lived
     workflow artifacts (`retention-days: 1`).
  2. `signpath/github-action-submit-signing-request@v2` signs each binary and writes the signed
     `winwright.exe` back to `stage/<arch>/`.
  3. Packaging zips the signed executables, computes `.sha256` checksums, and fills
     `winget-manifests.zip` **after** signing so all hashes match the signed downloads.
