use objc2::rc::Retained;
use objc2_foundation::NSString;
use std::cell::Cell;

const ASSERTION_TYPE: &str = "PreventUserIdleSystemSleep";
const ASSERTION_NAME: &str = "Fief: a session is working";
const ASSERTION_LEVEL_ON: u32 = 255;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: *const NSString,
        level: u32,
        name: *const NSString,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

#[derive(Default)]
pub(super) struct IdleSleepAssertion(Cell<Option<u32>>);

impl IdleSleepAssertion {
    pub(super) fn set_active(&self, active: bool) -> Result<(), i32> {
        match (active, self.0.get()) {
            (true, None) => {
                let assertion_type = NSString::from_str(ASSERTION_TYPE);
                let name = NSString::from_str(ASSERTION_NAME);
                let mut id = 0;
                let result = unsafe {
                    IOPMAssertionCreateWithName(
                        Retained::as_ptr(&assertion_type),
                        ASSERTION_LEVEL_ON,
                        Retained::as_ptr(&name),
                        &mut id,
                    )
                };
                if result != 0 {
                    return Err(result);
                }
                self.0.set(Some(id));
            }
            (false, Some(id)) => {
                let result = unsafe { IOPMAssertionRelease(id) };
                if result != 0 {
                    return Err(result);
                }
                self.0.set(None);
            }
            _ => {}
        }
        Ok(())
    }
}

impl Drop for IdleSleepAssertion {
    fn drop(&mut self) {
        if let Err(code) = self.set_active(false) {
            eprintln!("Fief: could not release the idle sleep assertion: {code:#x}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSDictionary, NSNumber};
    use std::ptr;

    type AssertionsByProcess = NSDictionary<NSNumber, NSArray<NSDictionary<NSString, AnyObject>>>;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMCopyAssertionsByProcess(assertions: *mut *mut AssertionsByProcess) -> i32;
    }

    fn assertion_count() -> usize {
        let mut raw = ptr::null_mut();
        assert_eq!(unsafe { IOPMCopyAssertionsByProcess(&mut raw) }, 0);
        let assertions = unsafe { Retained::from_raw(raw) }.expect("assertions by process");
        let pid = NSNumber::new_u32(std::process::id());
        let Some(process_assertions) = assertions.objectForKey(&pid) else {
            return 0;
        };
        let type_key = NSString::from_str("AssertType");
        let name_key = NSString::from_str("AssertName");
        let level_key = NSString::from_str("AssertLevel");
        let assertion_type = NSString::from_str("PreventUserIdleSystemSleep");
        let name = NSString::from_str(ASSERTION_NAME);
        process_assertions
            .iter()
            .filter(|entry| {
                entry
                    .objectForKey(&type_key)
                    .and_then(|value| value.downcast::<NSString>().ok())
                    .is_some_and(|value| value.isEqualToString(&assertion_type))
                    && entry
                        .objectForKey(&name_key)
                        .and_then(|value| value.downcast::<NSString>().ok())
                        .is_some_and(|value| value.isEqualToString(&name))
                    && entry
                        .objectForKey(&level_key)
                        .and_then(|value| value.downcast::<NSNumber>().ok())
                        .is_some_and(|value| value.unsignedIntValue() == 255)
            })
            .count()
    }

    #[test]
    fn macos_holds_one_idle_system_sleep_assertion_until_released() {
        objc2::rc::autoreleasepool(|_| {
            let assertion = IdleSleepAssertion::default();
            assert_eq!(assertion_count(), 0);
            assertion.set_active(true).expect("create the assertion");
            assert_eq!(assertion_count(), 1);
            assertion.set_active(true).expect("keep the assertion");
            assert_eq!(assertion_count(), 1);
            assertion.set_active(false).expect("release the assertion");
            assert_eq!(assertion_count(), 0);
            assertion
                .set_active(true)
                .expect("create another assertion");
            assert_eq!(assertion_count(), 1);
            drop(assertion);
            assert_eq!(assertion_count(), 0);
        });
    }
}
