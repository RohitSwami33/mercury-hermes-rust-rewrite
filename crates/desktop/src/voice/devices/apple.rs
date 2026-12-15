//! Route this engine's input unit only. Never change the system default.
//! Core Audio device IDs are transient, so enumerate and resolve again at open.
use super::{Choice, LIST_ERROR, routing};
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use objc2::{Encoding, RefEncode};
use objc2_avf_audio::AVAudioInputNode;
use std::{ffi::c_void, mem::size_of, ptr};

use super::routing::{Property, address};

// These calls require the Core Audio frameworks and a live engine.
// Response validation and routing decisions are exercised in routing.rs.

const SYSTEM: u32 = 1;
const DEVICES: Property = address(b"dev#", b"glob");
const NAME: Property = address(b"lnam", b"glob");
const STREAMS: Property = address(b"stm#", b"inpt");
const CURRENT_DEVICE: u32 = 2000;
const ROUTE_ERROR: &str = "Could not route the microphone. Check the device and refresh.";

#[repr(C)]
struct Unit {
    _private: [u8; 0],
}

// SAFETY: AVAudioIONode.audioUnit returns a pointer to this opaque SDK type.
unsafe impl RefEncode for Unit {
    const ENCODING_REF: Encoding =
        Encoding::Pointer(&Encoding::Struct("OpaqueAudioComponentInstance", &[]));
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: u32,
        address: *const Property,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: u32,
        address: *const Property,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioUnitSetProperty(
        unit: *mut Unit,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> i32;
    fn AudioUnitGetProperty(
        unit: *mut Unit,
        property: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[cfg_attr(test, mutants::skip)]
fn size(id: u32, property: &Property) -> Result<u32, String> {
    let mut bytes = 0;
    // SAFETY: both properties have no qualifier and return a UInt32 byte count.
    let status =
        unsafe { AudioObjectGetPropertyDataSize(id, property, 0, ptr::null(), &mut bytes) };
    routing::property_size(status, bytes)
}

#[cfg_attr(test, mutants::skip)]
fn name(id: u32) -> Result<String, String> {
    let mut name: CFStringRef = ptr::null();
    let mut bytes = size_of::<CFStringRef>() as u32;
    // SAFETY: kAudioObjectPropertyName returns one retained CFStringRef.
    let status = unsafe {
        AudioObjectGetPropertyData(
            id,
            &NAME,
            0,
            ptr::null(),
            &mut bytes,
            ptr::addr_of_mut!(name).cast(),
        )
    };
    if !routing::valid_name_response(status, name.is_null(), bytes) {
        return Err(LIST_ERROR.into());
    }
    Ok(unsafe { CFString::wrap_under_create_rule(name) }.to_string())
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::voice) fn inputs() -> Result<Vec<(String, u32)>, String> {
    let mut bytes = size(SYSTEM, &DEVICES)?;
    routing::input_list(
        bytes,
        |ids| {
            // SAFETY: the checked buffer has exactly the supplied number of writable bytes.
            let status = unsafe {
                AudioObjectGetPropertyData(
                    SYSTEM,
                    &DEVICES,
                    0,
                    ptr::null(),
                    &mut bytes,
                    ids.as_mut_ptr().cast(),
                )
            };
            (status, bytes)
        },
        |id| size(id, &STREAMS),
        name,
    )
}

#[cfg_attr(test, mutants::skip)]
fn unit(input: &AVAudioInputNode) -> *mut Unit {
    // SAFETY: the engine owns the input node and its audio unit for this operation.
    unsafe { objc2::msg_send![input, audioUnit] }
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::voice) fn current(input: &AVAudioInputNode) -> Option<u32> {
    let unit = unit(input);
    if unit.is_null() {
        return None;
    }
    let mut id = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: kAudioOutputUnitProperty_CurrentDevice, global scope, element zero,
    // returns one AudioDeviceID. The unit is borrowed, never disposed here.
    let status = unsafe {
        AudioUnitGetProperty(
            unit,
            CURRENT_DEVICE,
            0,
            0,
            ptr::addr_of_mut!(id).cast(),
            &mut bytes,
        )
    };
    routing::device_id(status, bytes, id)
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::voice) fn route(
    input: &AVAudioInputNode,
    choice: &Choice,
) -> Result<(Option<u32>, String), String> {
    if matches!(choice, Choice::Default) {
        let label = current(input)
            .and_then(|id| name(id).ok())
            .unwrap_or_else(|| choice.to_string());
        return Ok((None, label));
    }
    let id = choice.resolve("microphone", || None, inputs)?;
    let unit = unit(input);
    if unit.is_null() {
        return Err(ROUTE_ERROR.into());
    }
    // SAFETY: the same property accepts exactly one live AudioDeviceID before
    // the tap is installed. Verify the readback before capturing any samples.
    let status =
        unsafe { AudioUnitSetProperty(unit, CURRENT_DEVICE, 0, 0, ptr::addr_of!(id).cast(), 4) };
    let label = name(id)?;
    if !routing::readback(status, id, current(input), choice, &label) {
        return Err(ROUTE_ERROR.into());
    }
    Ok((Some(id), label))
}
