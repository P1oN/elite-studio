# Elite Studio

A native macOS profile editor and input tester for the **Xbox Elite Wireless Controller Series 2**. Configure your controller over USB-C, then unplug it and use the saved profile over Bluetooth with Elite Studio closed.

[![Скачать для macOS](docs/download-macos.svg)](https://github.com/P1oN/elite-studio/releases/latest/download/Elite-Studio-macos-arm64.zip)

**macOS 27 or later · Apple silicon · Xbox Elite Series 2**

## Install

- **DMG installer.** When `Elite-Studio-macos-arm64.dmg` is available under **Assets**, open it and drag **Elite Studio** to **Applications**. [Latest release](https://github.com/P1oN/elite-studio/releases/latest)
- **ZIP download.** Use the button above to download the latest archive, then unpack it and move **Elite Studio.app** to **Applications**.

![Elite Studio interface mockup showing the rear view and F-key assignments for all four paddles](design/elite-studio-preview.png)

*Interface mockup.*

## What you can do

| Feature | Support |
| --- | --- |
| **Read hardware profiles** | View all three saved slots and both Standard and Shift layouts over USB. |
| **Remap buttons and paddles** | Edit the Standard layout in slot 3. Assign supported gamepad outputs, disable inputs, or map all four paddles to F1–F12 when a compatible keyboard layout already exists in a saved profile. |
| **Preview and verify** | Review changes before writing. Elite Studio backs up the original profiles locally and reads all three slots back to verify the result. |
| **Test input** | See live buttons and axes, check individual paddle presses over USB, and inspect F-key reports from the controller over Bluetooth. |
| **Update controller firmware** | Compare versions over USB and install firmware from Microsoft's Xbox Accessories catalog. Experimental on Elite Series 2. |

## Build and run

You’ll need an Apple silicon Mac running macOS 27 or later, a current Rust toolchain with Cargo, and Apple developer tools with Clang and the macOS SDK.

```sh
git clone https://github.com/P1oN/elite-studio.git
cd elite-studio
./scripts/build-app.sh
open "dist/Elite Studio.app"
```

1. Connect the controller with a USB-C data cable and select **Read from USB**.
2. Select slot 3, edit the Standard layout, and choose **Review Changes…** before confirming.
3. Open **? → Input diagnostics** to test your inputs. For raw paddle presses over USB, select **Start USB test**.

macOS asks for administrator authorization when Elite Studio accesses the controller directly over USB. Bluetooth F-key diagnostics use the system’s Input Monitoring permission.

Elite Studio checks GitHub Releases at startup. When a newer stable build is available, **Download** opens its macOS installer in your browser. Releases with only a ZIP use the archive.

To update the controller, connect one Elite Series 2 with a USB-C data cable and open **Firmware… → Check for Firmware**. Elite Studio shows each component's installed and available versions, marks Microsoft beta packages, and asks you to confirm before writing. Keep the USB cable connected until the controller restarts and Elite Studio verifies the versions.

## Development

```sh
MACOSX_DEPLOYMENT_TARGET=27.0 cargo test --locked --workspace
python3 scripts/check-app.py
```

Run the bundle check after building the app. It verifies the signature, the bundled USB helper, and offline profile previews.

| Directory | Contents |
| --- | --- |
| [`src/`](src/) | Native GPUI application, profile editor, and input diagnostics |
| [`profiles/`](profiles/) | Shared profile model and write planning |
| [`helper/`](helper/) | USB helper, profile I/O, and test fixtures |
| [`scripts/`](scripts/) | macOS app and installer build and verification |

- [Руководство на русском](docs/guide.ru.md) covers profiles, permissions, signing, and hardware test results.
- [USB helper reference](helper/README.md) covers the CLI and data format.
- [GIP protocol notes](helper/UPSTREAM-PROTOCOL.md) describe the USB exchange.
- [Roadmap](ToDo.md) tracks firmware update work.

### Release downloads

Pushing a version tag triggers GitHub Actions to sign, notarize, and publish `Elite-Studio-macos-arm64.dmg` and `Elite-Studio-macos-arm64.zip`. The download button uses the permanent ZIP link for the latest release. [Release setup and publishing](docs/releases.md)

## License

The original Elite Studio code is available under the [MIT License](LICENSE). The USB transport and firmware updater include third-party code under its respective licenses. [xbelite2-configurator](helper/LICENSE-xbelite2-configurator) · [libusb](helper/libusb/LICENSE) · [xboxctl](helper/LICENSE-xboxctl)
