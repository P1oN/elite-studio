use std::{cell::Cell, ffi::c_void, ptr::NonNull};

use objc2_core_foundation::{CFRunLoop, kCFRunLoopCommonModes};
use objc2_io_kit::{
    IOIteratorNext, IONotificationPort, IOObjectRelease, IOServiceAddMatchingNotification,
    IOServiceMatching, io_iterator_t, kIOFirstMatchNotification, kIOMainPortDefault,
    kIOTerminatedNotification,
};

use super::RegistryHandle;

pub(super) struct DeviceNotifications {
    port: NonNull<IONotificationPort>,
    iterators: Vec<RegistryHandle>,
    changed: Box<Cell<bool>>,
}

impl DeviceNotifications {
    pub(super) fn open() -> Option<Self> {
        let run_loop = CFRunLoop::main()?;
        let mode = unsafe { kCFRunLoopCommonModes }?;
        let port = NonNull::new(IONotificationPort::create(unsafe { kIOMainPortDefault }))?;
        let mut watch = Self {
            port,
            iterators: Vec::new(),
            changed: Box::new(Cell::new(true)),
        };
        let source = unsafe { IONotificationPort::run_loop_source(port.as_ptr()) }?;
        let state = NonNull::from(watch.changed.as_ref()).cast::<c_void>();
        for class in [c"IOUSBHostDevice", c"IOHIDDevice"] {
            for event in [kIOFirstMatchNotification, kIOTerminatedNotification] {
                let matching = unsafe { IOServiceMatching(class.as_ptr()) }?;
                let mut iterator = 0;
                // IOKit consumes the matching dictionary. The callback runs on the main loop;
                // changed has a stable address until the port is destroyed.
                let status = unsafe {
                    IOServiceAddMatchingNotification(
                        port.as_ptr(),
                        event.as_ptr().cast_mut().cast(),
                        Some((&**matching).into()),
                        Some(changed),
                        state.as_ptr(),
                        &mut iterator,
                    )
                };
                if status != 0 || iterator == 0 {
                    return None;
                }
                watch.iterators.push(RegistryHandle(iterator));
                drain(iterator);
            }
        }
        run_loop.add_source(Some(&source), Some(mode));
        Some(watch)
    }

    pub(super) fn take_changed(&self) -> bool {
        self.changed.replace(false)
    }
}

impl Drop for DeviceNotifications {
    fn drop(&mut self) {
        self.iterators.clear();
        // Destroy also invalidates the run-loop source. This and all callbacks use the main loop.
        unsafe { IONotificationPort::destroy(self.port.as_ptr()) };
    }
}

unsafe extern "C-unwind" fn changed(context: *mut c_void, iterator: io_iterator_t) {
    drain(iterator);
    unsafe { &*context.cast::<Cell<bool>>() }.set(true);
}

fn drain(iterator: io_iterator_t) {
    // Draining arms the iterator for subsequent arrivals or removals.
    loop {
        let object = IOIteratorNext(iterator);
        if object == 0 {
            break;
        }
        IOObjectRelease(object);
    }
}
