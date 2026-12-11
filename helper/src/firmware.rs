use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use sha2::{Digest, Sha256};

use crate::{
    device::{InterruptIo, usb::Native},
    firmware_wire::{Component, MAX_PACKAGE_SIZE, PROGRESS_SOCKET, Progress, Request},
    gip::{
        frame,
        rdhm::{Package, Version},
        updater::{Event, Link, Options, Plan, Updater},
    },
};

fn progress(event: &Event) -> Option<Progress> {
    Some(match *event {
        Event::Info(_) => Progress::CheckingVersions,
        Event::Begin {
            component, size, ..
        } => Progress::Component {
            id: component,
            done: 0,
            total: size,
        },
        Event::Block {
            component,
            done,
            total,
            ..
        } => Progress::Component {
            id: component,
            done,
            total,
        },
        Event::Reset => Progress::Restarting,
        Event::Reconnected => Progress::Reconnected,
        Event::Retry { .. } => Progress::RetryingRead,
        _ => return None,
    })
}

fn publish(socket: &std::os::unix::net::UnixDatagram, update: Progress) {
    if let Ok(message) = serde_json::to_vec(&update) {
        let _ = socket.send(&message);
    }
}

pub(crate) fn run(request: Request) -> Result<Vec<Component>> {
    ensure!(
        request.approved.is_none() || crate::firmware_wire::INSTALL_ENABLED,
        "This build supports firmware comparison only"
    );
    let package = read_package(&request)?;
    let mut usb = FirmwareUsb::open(request.serial)?;
    let options = Options::default();
    // The package path was confined and checked by read_package above.
    // A missed UI update must never block the controller.
    let socket = request.approved.as_ref().and_then(|_| {
        let socket = std::os::unix::net::UnixDatagram::unbound().ok()?;
        socket.set_nonblocking(true).ok()?;
        socket
            .connect(Path::new(&request.path).with_file_name(PROGRESS_SOCKET))
            .ok()?;
        Some(socket)
    });
    let mut report = |event: &Event| {
        if let (Some(socket), Some(update)) = (&socket, progress(event)) {
            publish(socket, update);
        }
    };
    let mut updater = Updater::new(&mut usb, options.clone(), &mut report);
    let checked = updater.plan(&package).map_err(|error| anyhow!(error))?;
    let mut plan = components(&checked)?;
    if let Some(approved) = request.approved {
        confirm(&plan, &approved)?;
        let changed = updater
            .run_planned(&package, checked)
            .map_err(|error| anyhow!(error))
            .context(
                "Firmware installation stopped. Reconnect the controller and check its version",
            )?;
        ensure!(
            changed,
            "The controller already reports the approved firmware. Check again"
        );
        usb.reconnect(options.reset_timeout)
            .map_err(|error| anyhow!(error))
            .context("The controller did not return after restart")?;
        if let Some(socket) = &socket {
            publish(socket, Progress::Verifying);
        }
        let mut verify_events = |_: &Event| {};
        let mut verifier = Updater::new(&mut usb, options, &mut verify_events);
        plan = components(
            &verifier
                .plan(&package)
                .map_err(|error| anyhow!(error))
                .context("Could not verify the firmware after installation")?,
        )?;
        ensure!(
            plan.len() == approved.len()
                && approved.iter().all(|expected| plan
                    .iter()
                    .any(|actual| actual.id == expected.id
                        && actual.installed == expected.available
                        && actual.available == expected.available)),
            "Firmware versions after restart differ from the approved package"
        );
        verifier.report_verified();
    }
    usb.native()
        .release()
        .context("Could not return the controller to macOS")?;
    Ok(plan)
}

fn read_package(request: &Request) -> Result<Package> {
    let path = Path::new(&request.path);
    let confined = path.parent().is_some_and(|directory| {
        directory.parent() == Some(Path::new("/private/tmp"))
            && directory
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.strip_prefix("elite-firmware-").is_some_and(|nonce| {
                        nonce.len() == 12 && nonce.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    })
                })
    });
    ensure!(
        confined && path.file_name().is_some_and(|name| name == "firmware.bin"),
        "Invalid firmware staging path"
    );
    let serial = request.serial.strip_prefix("serial-").unwrap_or_default();
    ensure!(
        (2..=512).contains(&serial.len())
            && serial.len().is_multiple_of(2)
            && serial.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "The controller must report a USB serial number"
    );
    let file = open_staged_package(path.parent().expect("validated staging directory"))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && (1..=MAX_PACKAGE_SIZE).contains(&metadata.len()),
        "Invalid firmware file size"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_PACKAGE_SIZE + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_PACKAGE_SIZE
            && hex::encode(Sha256::digest(&bytes)) == request.sha256,
        "Microsoft firmware checksum mismatch"
    );
    let package = Package::parse(&bytes).map_err(|error| anyhow!(error))?;
    ensure!(
        (package.vendor_id, package.product_id) == (0x045e, 0x0b00)
            && package.version == Version(request.version),
        "The firmware package does not match the Elite Series 2 version from Microsoft"
    );
    Ok(package)
}

fn open_staged_package(path: &Path) -> Result<File> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .context("Could not open the firmware staging directory")?;
    // Resolve the final name inside the pinned directory and do not follow symlinks.
    let descriptor = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"firmware.bin".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error()).context("Could not open the staged firmware");
    }
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

fn components(plan: &Plan) -> Result<Vec<Component>> {
    let components = &plan.components;
    ensure!(
        !components.is_empty(),
        "The firmware has no updatable components"
    );
    Ok(components
        .iter()
        .map(|component| Component {
            id: component.id,
            installed: component.device.0,
            available: component.package.0,
        })
        .collect())
}

fn confirm(actual: &[Component], approved: &[Component]) -> Result<()> {
    ensure!(
        actual == approved,
        "Controller firmware has changed. Check for firmware again before installing"
    );
    ensure!(
        actual
            .iter()
            .all(|component| component.installed <= component.available),
        "This package would downgrade a firmware component"
    );
    ensure!(
        actual
            .iter()
            .any(|component| component.installed < component.available),
        "The controller is already up to date"
    );
    Ok(())
}

struct FirmwareUsb {
    native: Option<Native>,
    serial: String,
}

impl FirmwareUsb {
    fn open(serial: String) -> Result<Self> {
        let mut native = Native::open().context("Could not open the controller over USB")?;
        Self::start(&mut native, &serial)?;
        Ok(Self {
            native: Some(native),
            serial,
        })
    }

    fn start(native: &mut Native, serial: &str) -> Result<()> {
        ensure!(
            native.serial() == Some(serial),
            "The connected Elite Series 2 is different from the selected controller"
        );
        native.write(&frame::packet(
            frame::CMD_SET_DEVICE_STATE,
            frame::FLAG_SYSTEM,
            1,
            &[frame::STATE_START],
        ))
    }

    fn native(&mut self) -> &mut Native {
        self.native.as_mut().expect("firmware USB session is open")
    }
}

impl Link for FirmwareUsb {
    fn send(&mut self, packet: &[u8]) -> Result<(), String> {
        self.native()
            .write(packet)
            .map_err(|error| format!("{error:#}"))
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let mut bytes = [0; 64];
        self.native()
            .read_reports(&mut bytes, timeout)
            .map(|size| size.map(|size| bytes[..size].to_vec()))
            .map_err(|error| format!("{error:#}"))
    }

    fn reconnect(&mut self, timeout: Duration) -> Result<(), String> {
        drop(self.native.take());
        let deadline = Instant::now() + timeout;
        loop {
            match Native::open() {
                Ok(mut native) => {
                    Self::start(&mut native, &self.serial).map_err(|error| format!("{error:#}"))?;
                    self.native = Some(native);
                    return Ok(());
                }
                Err(error) if Instant::now() >= deadline => return Err(format!("{error:#}")),
                Err(_) => thread::sleep(Duration::from_millis(250)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "experimental-firmware-install"))]
    #[test]
    fn ordinary_build_refuses_install_before_opening_files_or_usb() {
        let request = Request {
            path: String::new(),
            serial: String::new(),
            sha256: String::new(),
            version: [0; 4],
            approved: Some(Vec::new()),
        };
        assert!(
            run(request)
                .unwrap_err()
                .to_string()
                .contains("comparison only")
        );
    }

    #[test]
    fn progress_cannot_claim_success_or_block_the_updater() {
        let (sender, receiver) = std::os::unix::net::UnixDatagram::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let event = Event::Block {
            component: 3,
            address: 42,
            done: 256,
            total: 512,
            written: true,
        };
        publish(&sender, progress(&event).unwrap());
        let mut bytes = [0; 128];
        let n = receiver.recv(&mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Progress>(&bytes[..n]).unwrap(),
            Progress::Component {
                id: 3,
                done: 256,
                total: 512
            }
        );
        assert!(progress(&Event::Verified).is_none());
        drop(receiver);
        publish(&sender, Progress::Verifying);
    }

    #[test]
    fn approval_is_bound_to_the_comparison_and_never_downgrades() {
        let change = Component {
            id: 3,
            installed: [5, 22, 1, 0],
            available: [5, 23, 6, 0],
        };
        assert!(confirm(std::slice::from_ref(&change), std::slice::from_ref(&change)).is_ok());
        let downgrade = Component {
            id: 4,
            installed: [5, 24, 1, 0],
            available: [5, 23, 6, 0],
        };
        let mixed = [change.clone(), downgrade];
        assert!(confirm(&mixed, &mixed).is_err());
        let current = Component {
            installed: change.available,
            ..change.clone()
        };
        assert!(confirm(std::slice::from_ref(&current), &[change]).is_err());
        assert!(
            confirm(
                std::slice::from_ref(&current),
                std::slice::from_ref(&current)
            )
            .is_err()
        );
    }
}
