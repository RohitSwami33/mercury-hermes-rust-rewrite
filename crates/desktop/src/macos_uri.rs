//! Receive LaunchServices URL Apple events without replacing Iced's app delegate.
use objc2::{define_class, msg_send, sel, MainThreadOnly};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{MainThreadMarker, NSObject};

const GET_URL: u32 = u32::from_be_bytes(*b"GURL"); // kInternetEventClass / kAEGetURL
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----"); // keyDirectObject
const UTF8_ENCODING: usize = 4;

define_class!(
    // NSObject has no subclassing requirements; the handler is kept on the main thread.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "MercuryOAuthURLHandler"]
    #[ivars = ()]
    pub(super) struct UrlHandler;

    impl UrlHandler {
        // NSAppleEventManager calls this selector with an event and reply descriptor.
        #[unsafe(method(handleGetURL:withReplyEvent:))]
        fn handle(&self, event: Option<&AnyObject>, _reply: Option<&AnyObject>) {
            // Never unwind across the Objective-C callback boundary.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let Some(event) = event else { return };
                let descriptor: *mut AnyObject = msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT];
                let Some(descriptor) = descriptor.as_ref() else { return };
                let value: *mut AnyObject = msg_send![descriptor, stringValue];
                let Some(value) = value.as_ref() else { return };
                let length: usize = msg_send![value, lengthOfBytesUsingEncoding: UTF8_ENCODING];
                if length == 0 || length > 4096 { return; }
                let bytes: *const std::ffi::c_char = msg_send![value, UTF8String];
                if bytes.is_null() { return; }
                let bytes = std::slice::from_raw_parts(bytes.cast::<u8>(), length);
                let Ok(uri) = std::str::from_utf8(bytes) else { return };
                if uri.as_bytes().contains(&0) { return; }
                if let Ok(root) = mercury_engine::Session::default_dir() {
                    let _ = super::handoff_ipc::send(&root, uri);
                }
            }));
        }
    }
);

/// Install before the event loop starts, and keep the handler alive until it ends.
pub(super) fn install() -> Option<Retained<UrlHandler>> {
    let main = MainThreadMarker::new()?;
    let app_class = AnyClass::get(c"NSApplication")?;
    let app: *mut AnyObject = unsafe { msg_send![app_class, sharedApplication] };
    unsafe { app.as_ref()?; }
    let class = AnyClass::get(c"NSAppleEventManager")?;
    let manager: *mut AnyObject = unsafe { msg_send![class, sharedAppleEventManager] };
    let manager = unsafe { manager.as_ref()? };
    let allocated = UrlHandler::alloc(main).set_ivars(());
    // SAFETY: NSObject's init and the documented Apple-event selector have these signatures.
    let handler: Retained<UrlHandler> = unsafe { msg_send![super(allocated), init] };
    unsafe {
        let _: () = msg_send![manager, setEventHandler: &*handler,
            andSelector: sel!(handleGetURL:withReplyEvent:),
            forEventClass: GET_URL, andEventID: GET_URL];
    }
    Some(handler)
}
