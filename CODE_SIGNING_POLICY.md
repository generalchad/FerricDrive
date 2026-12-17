# Release artifact integrity policy

The published `v0.16.0` release predates signing and is unsigned. The release
workflow now uses Sigstore keyless signing for subsequent releases. The
detached SHA-256 checksum detects accidental corruption; the signature bundle
establishes that the archive was signed by the FerricDrive release workflow.

## What official releases contain

Official releases built by `.github/workflows/release.yml` contain a Linux
x86-64 archive, a detached `.sha256` file, a `.sigstore.json` bundle, the
daemon and control binaries, the flyout, installer scripts, the systemd unit,
assets, and the optional Dolphin extension sources.

Pull-request builds, local builds, forks, and manually assembled archives do
not receive an official release claim.

## Source and signing provenance

- Repository: <https://github.com/generalchad/FerricDrive>
- License: MIT
- Build system: clean GitHub-hosted runners
- Release trigger: a `v*` tag or a dispatch from `main`
- Signing: GitHub Actions OIDC identity, Sigstore Fulcio certificate and
  transparency-log bundle; no long-lived signing key or repository secret
- Accepted signer: `.github/workflows/release.yml` on the matching version tag
  or on `main` for a manually dispatched release
- OIDC issuer: `https://token.actions.githubusercontent.com`
- Dependency lock: `Cargo.lock` is present; release builds should not update it

The publish job has only the repository-write and OIDC-token permissions
needed to publish and sign. It verifies the signature before uploading release
assets. Protect `main` and version tags, and restrict who can dispatch the
release workflow: repository or workflow compromise can still produce a
validly signed malicious release.

## Verify a download

Install Cosign from its [official instructions](https://docs.sigstore.dev/cosign/system_config/installation/),
then verify the archive with its bundle:

```bash
version=v1.2.3
archive="onedrive-linux-$version-x86_64.tar.gz"
identity_regex="^https://github\\.com/generalchad/FerricDrive/\\.github/workflows/release\\.yml@refs/(tags/${version//./\\.}|heads/main)$"
cosign verify-blob "$archive" \
  --bundle "$archive.sigstore.json" \
  --certificate-identity-regexp "$identity_regex" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
sha256sum -c "$archive.sha256"
```

The `install.sh` remote-release path performs both checks before extraction and
installation. It requires `cosign` in `PATH` and rejects a missing, invalid, or
wrong-identity signature. `install.sh --local` remains available for a locally
trusted build and does not verify a release signature.

Inspect the archive before running its installer:

```bash
tar tzf "$archive" | sed -n '1,80p'
```

The installer writes user-level binaries and desktop/systemd configuration.

## Incident response and revocation

Keyless certificates are short-lived and there is no publisher private key to
rotate. If the repository, workflow, signing identity, or Sigstore trust
service is compromised:

1. disable the release workflow and restrict compromised repository access;
2. mark affected releases as compromised and publish rollback guidance;
3. remove malicious assets when they continue to put users at risk;
4. restore trusted workflow protection, then publish a corrected later version;
5. communicate the affected tags and recovery steps through [`SECURITY.md`](SECURITY.md).

Do not silently replace a published archive, checksum, or signature bundle.
Older releases without bundles remain unsigned and must not be presented as
having been verified by the new policy.
