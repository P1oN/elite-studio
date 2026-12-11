use std::{
    mem, ptr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use objc2::{
    ffi,
    runtime::{AnyClass, AnyObject, AnyProtocol, Bool, Imp, Sel},
    sel,
};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};

static DIRTY: AtomicBool = AtomicBool::new(false);
static PROMPTING: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_dirty(value: bool) {
    DIRTY.store(value, Ordering::Release);
}

// Only run a nested modal loop from AppKit's termination callback, outside
// GPUI's borrow of the window. The default Return/Escape answer is Cancel.
fn discard_on_quit() -> bool {
    use objc2_app_kit::{NSAlert, NSAlertSecondButtonReturn};
    use objc2_foundation::{MainThreadMarker, ns_string};
    if !DIRTY.load(Ordering::Acquire) {
        return true;
    }
    let Some(main) = MainThreadMarker::new() else {
        return false;
    };
    if PROMPTING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let alert = NSAlert::new(main);
    alert.setMessageText(ns_string!("Discard unsaved changes and quit?"));
    alert.setInformativeText(ns_string!(
        "Slot 3 drafts in both paddle modes will be lost."
    ));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    alert.addButtonWithTitle(ns_string!("Discard and Quit"));
    let discard = alert.runModal() == NSAlertSecondButtonReturn;
    PROMPTING.store(false, Ordering::Release);
    if discard {
        set_dirty(false);
    }
    discard
}

static OPERATIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
pub(crate) struct QuitGuard {
    installed: bool,
}

impl QuitGuard {
    // GPUI 0.2.2 registers this class before main() and assigns the delegate
    // when it starts its AppKit loop. Install before AppKit sees the delegate.
    pub(crate) fn install() -> Self {
        let installed = AnyClass::get(c"GPUIApplicationDelegate").is_some_and(install_callback);
        Self { installed }
    }

    pub(crate) fn begin_operation(&self) -> Option<OperationGuard> {
        if !self.installed {
            return None;
        }
        OPERATIONS.fetch_add(1, Ordering::AcqRel);
        Some(OperationGuard(()))
    }
}

pub(crate) struct OperationGuard(());

impl Drop for OperationGuard {
    fn drop(&mut self) {
        OPERATIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn install_callback(class: &AnyClass) -> bool {
    let selector = sel!(applicationShouldTerminate:);
    if class.instance_method(selector).is_some() {
        return false;
    }
    let Some(protocol) = AnyProtocol::get(c"NSApplicationDelegate") else {
        return false;
    };
    // The protocol publishes the Objective-C ABI for this optional instance method.
    let method =
        unsafe { ffi::protocol_getMethodDescription(protocol, selector, Bool::NO, Bool::YES) };
    if method.name != Some(selector) || method.types.is_null() {
        return false;
    }
    type Callback =
        extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> NSApplicationTerminateReply;
    // The runtime stores typed Objective-C method implementations as untyped IMPs.
    unsafe {
        ffi::class_addMethod(
            ptr::from_ref(class).cast_mut(),
            selector,
            mem::transmute::<Callback, Imp>(should_terminate),
            method.types,
        )
        .as_bool()
    }
}

extern "C-unwind" fn should_terminate(
    _: &AnyObject,
    _: Sel,
    _: &NSApplication,
) -> NSApplicationTerminateReply {
    termination_reply()
}

fn termination_reply() -> NSApplicationTerminateReply {
    if OPERATIONS.load(Ordering::Acquire) == 0
        && discard_on_quit()
        && OPERATIONS.load(Ordering::Acquire) == 0
    {
        NSApplicationTerminateReply::TerminateNow
    } else {
        NSApplicationTerminateReply::TerminateCancel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_gpui_accepts_the_appkit_veto_and_releases_it_with_the_job() {
        let guard = QuitGuard::install();
        assert!(guard.installed);
        let delegate = AnyClass::get(c"GPUIApplicationDelegate").unwrap();
        assert!(
            delegate
                .instance_method(sel!(applicationShouldTerminate:))
                .is_some()
        );
        assert_eq!(
            termination_reply(),
            NSApplicationTerminateReply::TerminateNow
        );
        let pending = guard.begin_operation().unwrap();
        assert_eq!(
            termination_reply(),
            NSApplicationTerminateReply::TerminateCancel
        );
        drop(pending);
        assert_eq!(
            termination_reply(),
            NSApplicationTerminateReply::TerminateNow
        );
    }
}
