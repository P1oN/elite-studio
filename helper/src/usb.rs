//! Owned libusb resources for one synchronous transaction. On Darwin an explicit
//! capture is device-wide. Pair it with one attach, even when configuration or claim fails.
use super::InterruptIo;
use crate::diagnostics::timed;
use anyhow::{Context as _, Result, anyhow, ensure};
use std::{ffi::CStr, fmt, mem::MaybeUninit, ptr, slice, thread, time::Duration};

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/libusb.rs"));
}

const INTERFACE: i32 = 0;
const IN: u8 = 0x82;
const OUT: u8 = 0x02;

struct Context(*mut ffi::libusb_context);
impl Drop for Context {
    fn drop(&mut self) {
        unsafe { ffi::libusb_exit(self.0) }
    }
}
struct Devices(*mut *mut ffi::libusb_device);
impl Drop for Devices {
    fn drop(&mut self) {
        unsafe { ffi::libusb_free_device_list(self.0, 1) }
    }
}
struct Config(*mut ffi::libusb_config_descriptor);
impl Drop for Config {
    fn drop(&mut self) {
        unsafe { ffi::libusb_free_config_descriptor(self.0) }
    }
}

fn checked(code: i32) -> Result<()> {
    if code < 0 {
        // libusb owns a process-lifetime, NUL-terminated label for every error code.
        let name = unsafe { CStr::from_ptr(ffi::libusb_error_name(code)) };
        Err(anyhow!("libusb: {} ({code})", name.to_string_lossy()))
    } else {
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct ControllerCount(usize);
impl fmt::Display for ControllerCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0 == 0 {
            "Elite Series 2 по USB не найден. Подключите его кабелем с передачей данных"
        } else {
            "Подключено несколько Elite Series 2 по USB. Оставьте подключённым один контроллер"
        })
    }
}
impl std::error::Error for ControllerCount {}

// Return the exact UTF-16 code units of a USB string descriptor. A lossy ASCII
// conversion could collapse two different serial numbers to the same identifier.
fn string_descriptor(
    handle: *mut ffi::libusb_device_handle,
    index: u8,
    language: u16,
) -> Option<Vec<u16>> {
    let mut bytes = [0u8; 255];
    let size = unsafe {
        ffi::libusb_control_transfer(
            handle,
            0x80,
            6,
            (3 << 8) | u16::from(index),
            language,
            bytes.as_mut_ptr(),
            bytes.len() as u16,
            500,
        )
    };
    if size < 4 || size != i32::from(bytes[0]) || bytes[1] != 3 || size % 2 != 0 {
        return None;
    }
    let (units, _) = bytes[2..size as usize].as_chunks::<2>();
    Some(units.iter().copied().map(u16::from_le_bytes).collect())
}

fn serial_number(handle: *mut ffi::libusb_device_handle, index: u8) -> Option<String> {
    if index == 0 {
        return None;
    }
    let languages = string_descriptor(handle, 0, 0)?;
    let units = string_descriptor(handle, index, *languages.first()?)?;
    let serial = String::from_utf16(&units).ok()?;
    (!serial.trim().is_empty()).then(|| format!("serial-{}", hex::encode(serial.as_bytes())))
}

pub(crate) struct Native {
    // Drop closes the handle before Rust drops its context field.
    _context: Context,
    handle: *mut ffi::libusb_device_handle,
    capture: Capture,
    serial: Option<String>,
    session_at_open: u64,
}

impl Native {
    pub(crate) fn open() -> Result<Self> {
        let mut context = ptr::null_mut();
        checked(unsafe { ffi::libusb_init(&mut context) }).context("Начало сеанса libusb")?;
        let context = Context(context);
        let mut list = ptr::null_mut();
        let count = unsafe { ffi::libusb_get_device_list(context.0, &mut list) };
        if count < 0 {
            checked(count as i32).context("Поиск контроллера USB")?;
        }
        let devices = Devices(list);
        let mut matches = Vec::new();
        // libusb returns count device pointers plus a terminating null. The list
        // owns each device reference until the handle acquires its own reference.
        for index in 0..count {
            let device = unsafe { *devices.0.offset(index) };
            let mut desc = MaybeUninit::uninit();
            checked(unsafe { ffi::libusb_get_device_descriptor(device, desc.as_mut_ptr()) })?;
            let desc = unsafe { desc.assume_init() };
            if (desc.idVendor, desc.idProduct) == (0x045e, 0x0b00) {
                matches.push((device, desc.iSerialNumber));
            }
        }
        let [(device, serial_index)] = matches[..] else {
            return Err(ControllerCount(matches.len()).into());
        };
        let mut handle = ptr::null_mut();
        checked(unsafe { ffi::libusb_open(device, &mut handle) })
            .context("Открытие контроллера USB")?;
        // The open handle now owns a device reference, including on early claim failure.
        drop(devices);
        let mut native = Self {
            _context: context,
            handle,
            capture: Capture::default(),
            serial: None,
            session_at_open: unsafe { ffi::libusb_get_session_data(device) },
        };
        timed("usb.claim", 0, || native.claim(device))?;
        // Capture grants control transfers on this handle. If no serial descriptor
        // exists, retain the connection generation seen before our own re-enumeration.
        native.serial = serial_number(handle, serial_index);
        Ok(native)
    }

    pub(super) fn identity(&self) -> Result<String> {
        identity_for(self.serial.as_ref(), self.session_at_open)
    }

    pub(crate) fn serial(&self) -> Option<&str> {
        self.serial.as_deref()
    }

    pub(super) fn returned_identity(&self) -> Result<String> {
        // libusb's Darwin backend updates this device object's session_data during
        // re-enumeration. A successful attach waits for that update. Looking up a
        // device by vendor/product or USB port here could instead bind a replacement.
        let device = unsafe { ffi::libusb_get_device(self.handle) };
        ensure!(
            !device.is_null(),
            "Не удалось получить возвращённый USB-контроллер"
        );
        let session = unsafe { ffi::libusb_get_session_data(device) };
        identity_for(self.serial.as_ref(), session)
    }

    pub(crate) fn release(&mut self) -> Result<()> {
        let handle = self.handle;
        self.capture.release(
            || {
                checked(unsafe { ffi::libusb_release_interface(handle, INTERFACE) })
                    .context("Освобождение интерфейса USB")
            },
            || {
                checked(unsafe { ffi::libusb_attach_kernel_driver(handle, INTERFACE) })
                    .context("Возврат USB-контроллера macOS")
            },
        )
    }

    fn claim(&mut self, device: *mut ffi::libusb_device) -> Result<()> {
        let handle = self.handle;
        let mut active = 0;
        // Some devices expose a configuration only after the Apple driver detaches.
        // As in the reference transport, use configuration 1 until it can be queried.
        let query = unsafe { ffi::libusb_get_configuration(handle, &mut active) };
        let config = if query < 0 || active == 0 {
            1
        } else {
            active as u8
        };
        let mut descriptor = ptr::null_mut();
        checked(unsafe {
            ffi::libusb_get_config_descriptor_by_value(device, config, &mut descriptor)
        })?;
        let descriptor = Config(descriptor);
        let select_alt = alt_setting(&descriptor)?;
        // On macOS detach captures all interfaces at once. Manual pairing also
        // reattaches the driver when claim fails (auto-detach uses release to do so).
        checked(unsafe { ffi::libusb_detach_kernel_driver(handle, INTERFACE) })
            .context("Захват USB-контроллера")?;
        self.capture.captured = true;
        checked(unsafe { ffi::libusb_get_configuration(handle, &mut active) })?;
        if i32::from(config) != active {
            checked(unsafe { ffi::libusb_set_configuration(handle, i32::from(config)) })?;
        }
        let result = unsafe { ffi::libusb_claim_interface(handle, INTERFACE) };
        if result < 0 {
            thread::sleep(Duration::from_millis(250));
            checked(unsafe { ffi::libusb_claim_interface(handle, INTERFACE) })
                .context("Захват интерфейса USB")?;
        }
        self.capture.claimed = true;
        if select_alt {
            checked(unsafe { ffi::libusb_set_interface_alt_setting(handle, INTERFACE, 0) })?;
        }
        Ok(())
    }
}

// All arrays borrow the immutable configuration owned by Config. Check for an empty
// array before forming each slice since libusb may represent an empty array as NULL.
fn alt_setting(config: &Config) -> Result<bool> {
    let desc = unsafe { &*config.0 };
    ensure!(
        desc.bNumInterfaces > 0,
        "Конфигурация USB не содержит интерфейсов"
    );
    let interfaces = unsafe { slice::from_raw_parts(desc.interface, desc.bNumInterfaces.into()) };
    for interface in interfaces {
        if interface.num_altsetting <= 0 {
            continue;
        }
        let settings = unsafe {
            slice::from_raw_parts(interface.altsetting, interface.num_altsetting as usize)
        };
        for setting in settings {
            if setting.bInterfaceNumber != 0
                || setting.bAlternateSetting != 0
                || setting.bNumEndpoints == 0
            {
                continue;
            }
            let endpoints =
                unsafe { slice::from_raw_parts(setting.endpoint, setting.bNumEndpoints.into()) };
            let has_interrupt = |address| {
                endpoints
                    .iter()
                    .any(|ep| ep.bEndpointAddress == address && ep.bmAttributes & 3 == 3)
            };
            ensure!(
                has_interrupt(IN) && has_interrupt(OUT),
                "Отсутствуют ожидаемые interrupt endpoints контроллера"
            );
            return Ok(settings.len() > 1);
        }
    }
    anyhow::bail!("Отсутствует ожидаемый USB-интерфейс 0")
}

impl Native {
    fn read_interrupt(
        &mut self,
        bytes: &mut [u8; 64],
        timeout: Duration,
        allow_partial_timeout: bool,
    ) -> Result<Option<usize>> {
        let mut count = 0;
        // libusb's zero timeout means wait forever. Round small remaining deadlines up.
        let millis = timeout.as_millis().clamp(1, u128::from(u32::MAX)) as u32;
        let code = unsafe {
            ffi::libusb_interrupt_transfer(
                self.handle,
                IN,
                bytes.as_mut_ptr(),
                bytes.len() as i32,
                &mut count,
                millis,
            )
        };
        read_size(code, count, bytes.len(), allow_partial_timeout)
    }
}

fn read_size(
    code: i32,
    count: i32,
    capacity: usize,
    allow_partial_timeout: bool,
) -> Result<Option<usize>> {
    let timed_out = code == ffi::libusb_error_LIBUSB_ERROR_TIMEOUT;
    if timed_out && count == 0 {
        return Ok(None);
    }
    if !timed_out || !allow_partial_timeout {
        checked(code).context("Чтение USB")?;
    }
    let count = usize::try_from(count).context("Некорректная длина чтения USB")?;
    ensure!(
        count <= capacity,
        "Входной отчёт USB превышает размер буфера"
    );
    Ok(Some(count))
}

impl InterruptIo for Native {
    fn read(&mut self, bytes: &mut [u8; 64], timeout: Duration) -> Result<Option<usize>> {
        self.read_interrupt(bytes, timeout, false)
    }

    fn read_reports(&mut self, bytes: &mut [u8; 64], timeout: Duration) -> Result<Option<usize>> {
        // libusb can return bytes from an interrupt transfer that reached its timeout.
        // The monitor can consume every complete frame in them and keep listening.
        self.read_interrupt(bytes, timeout, true)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let mut count = 0;
        // The C buffer is mutable for IN transfers only. OUT consumes the bytes synchronously.
        checked(unsafe {
            ffi::libusb_interrupt_transfer(
                self.handle,
                OUT,
                bytes.as_ptr().cast_mut(),
                bytes.len() as i32,
                &mut count,
                1000,
            )
        })
        .context("Передача USB")?;
        ensure!(count as usize == bytes.len(), "Короткая запись USB");
        Ok(())
    }
}

fn identity_for(serial: Option<&String>, session: u64) -> Result<String> {
    serial
        .cloned()
        .or_else(|| (session != 0).then(|| format!("session-{session:x}")))
        .context("Не удалось определить USB-контроллер для подтверждения записи")
}

#[derive(Default)]
struct Capture {
    claimed: bool,
    captured: bool,
}

impl Capture {
    fn release(
        &mut self,
        release: impl FnOnce() -> Result<()>,
        attach: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // Clear each flag before the call. Darwin may already have begun returning
        // the device when it reports an error; a second attach would unbalance its capture count.
        let interface = if std::mem::take(&mut self.claimed) {
            timed("usb.release", 0, release)
        } else {
            Ok(())
        };
        let driver = if std::mem::take(&mut self.captured) {
            timed("usb.reattach", 0, attach)
        } else {
            Ok(())
        };
        interface.and(driver)
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        let _ = self.release();
        unsafe { ffi::libusb_close(self.handle) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_monitor_can_keep_bytes_delivered_at_a_timeout() {
        let timeout = ffi::libusb_error_LIBUSB_ERROR_TIMEOUT;
        assert_eq!(read_size(timeout, 0, 64, true).unwrap(), None);
        assert_eq!(read_size(timeout, 51, 64, true).unwrap(), Some(51));
        assert!(read_size(timeout, 51, 64, false).is_err());
        assert!(read_size(timeout, 65, 64, true).is_err());
    }
    use std::cell::RefCell;

    #[test]
    fn releases_before_attach_and_never_repeats_an_attempt_when_dropped() {
        for (fail_release, fail_attach) in [(false, false), (true, false), (false, true)] {
            let mut capture = Capture {
                claimed: true,
                captured: true,
            };
            let calls = RefCell::new(Vec::new());
            let result = capture.release(
                || {
                    calls.borrow_mut().push("release");
                    ensure!(!fail_release);
                    Ok(())
                },
                || {
                    calls.borrow_mut().push("attach");
                    ensure!(!fail_attach);
                    Ok(())
                },
            );
            assert_eq!(result.is_err(), fail_release || fail_attach);
            assert_eq!(*calls.borrow(), ["release", "attach"]);
            capture
                .release(|| panic!("second release"), || panic!("second attach"))
                .unwrap();
        }
    }

    #[test]
    fn returned_session_identity_uses_the_current_generation_and_fails_if_unavailable() {
        assert_eq!(identity_for(None, 0x1a).unwrap(), "session-1a");
        assert_eq!(identity_for(None, 0x2b).unwrap(), "session-2b");
        assert!(identity_for(None, 0).is_err());
        assert_eq!(
            identity_for(Some(&"serial-6162".to_owned()), 0x2b).unwrap(),
            "serial-6162"
        );
    }
}
