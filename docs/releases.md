# Publishing a macOS release

The `macOS release` workflow builds on an Apple silicon runner with Xcode 27. A version tag runs the workspace tests, signs the USB helper and app with Developer ID, and submits the app to Apple. After attaching the notarization ticket, the workflow extracts the final ZIP and checks Gatekeeper, the USB helper checksum, and offline profile previews. It publishes the verified `Elite-Studio-macos-arm64.zip` and corresponding libusb source together.

## Configure signing once

Export the **Developer ID Application** identity and its private key from Keychain Access as a password-protected `.p12`. Create an **App Store Connect team API key** for notarization and record its Key ID and Issuer ID. [Developer ID certificates](https://developer.apple.com/help/account/certificates/create-developer-id-certificates) · [App Store Connect API keys](https://developer.apple.com/documentation/AppStoreConnectAPI/creating-api-keys-for-app-store-connect-api)

Add these [Actions secrets](https://github.com/P1oN/elite-studio/settings/secrets/actions) to the repository.

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE` | Base64-encoded `.p12` containing the Developer ID Application certificate and private key |
| `MACOS_CERTIFICATE_PASSWORD` | Password used to export the `.p12` |
| `APPLE_NOTARY_KEY` | Contents of the team API key `.p8` file |
| `APPLE_NOTARY_KEY_ID` | Key ID for that `.p8` |
| `APPLE_NOTARY_ISSUER` | App Store Connect Issuer ID |

## Publish a version

1. Set the new version in `Cargo.toml` and `CFBundleShortVersionString` in `packaging/Info.plist`. Increment `CFBundleVersion`, regenerate `Cargo.lock` with Cargo, and commit the changes to `main`.
2. Push a tag matching the version. For `0.1.1`, run the following from that commit.

   ```sh
   git tag v0.1.1
   git push origin v0.1.1
   ```

3. Follow the [Actions run](https://github.com/P1oN/elite-studio/actions/workflows/release.yml). The workflow publishes only after both release files are attached and their checksums match. The README button keeps its permanent download URL.

If a run fails, rerun the same workflow. It can resume an existing draft for the tag. To check the build and tests without signing secrets or publishing a release, run `gh workflow run release.yml --ref main`.

To verify the signing secrets and notarization before pushing a tag, run `gh workflow run release.yml --ref main -f verify_signing=true`. This branch run builds and verifies the release ZIP without publishing it.
