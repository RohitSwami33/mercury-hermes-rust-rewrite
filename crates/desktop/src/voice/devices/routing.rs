//! Validate Core Audio responses before a device is used by a recording.
use super::{Choice, LIST_ERROR};

#[repr(C)]
pub(super) struct Property {
    selector: u32,
    scope: u32,
    element: u32,
}

pub(super) const fn address(selector: &[u8; 4], scope: &[u8; 4]) -> Property {
    Property {
        selector: u32::from_be_bytes(*selector),
        scope: u32::from_be_bytes(*scope),
        element: 0,
    }
}

pub(super) fn property_size(status: i32, bytes: u32) -> Result<u32, String> {
    (status == 0)
        .then_some(bytes)
        .ok_or_else(|| LIST_ERROR.into())
}

pub(super) fn valid_name_response(status: i32, is_null: bool, bytes: u32) -> bool {
    status == 0 && !is_null && bytes == std::mem::size_of::<*const ()>() as u32
}

pub(in crate::voice) fn usable_format(channels: u32, rate: f64) -> bool {
    channels != 0 && rate.is_finite() && rate > 0.0
}

pub(in crate::voice) fn lost_input(
    epoch: u64,
    current: u64,
    recording: bool,
    selected: Option<bool>,
) -> bool {
    epoch == current && recording && selected == Some(false)
}

pub(in crate::voice) fn selected(
    requested: Option<u32>,
    current: impl FnOnce() -> Option<u32>,
) -> bool {
    requested.is_none_or(|id| current() == Some(id))
}

pub(super) fn device_id(status: i32, bytes: u32, id: u32) -> Option<u32> {
    (status == 0 && bytes == 4 && id != 0).then_some(id)
}

pub(super) fn readback(
    status: i32,
    expected: u32,
    actual: Option<u32>,
    choice: &Choice,
    label: &str,
) -> bool {
    status == 0 && actual == Some(expected) && matches!(choice,Choice::Named(name) if name==label)
}

pub(super) fn input_list(
    bytes: u32,
    fetch: impl FnOnce(&mut [u32]) -> (i32, u32),
    streams: impl Fn(u32) -> Result<u32, String>,
    name: impl Fn(u32) -> Result<String, String>,
) -> Result<Vec<(String, u32)>, String> {
    if bytes == 0 {
        return Ok(Vec::new());
    }
    if bytes > 65536 || !bytes.is_multiple_of(4) {
        return Err(LIST_ERROR.into());
    }
    let mut ids = vec![0u32; (bytes / 4) as usize];
    let (status, read) = fetch(&mut ids);
    if status != 0 || read != bytes {
        return Err(LIST_ERROR.into());
    }
    let mut inputs = Vec::new();
    for id in ids {
        if streams(id)? != 0 {
            inputs.push((name(id)?, id));
        }
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_properties_use_big_endian_ids_and_complete_name_pointers() {
        let key = address(b"dev#", b"glob");
        assert_eq!(
            (key.selector, key.scope, key.element),
            (0x64657623, 0x676c6f62, 0)
        );
        assert_eq!(property_size(0, 12).unwrap(), 12);
        assert!(property_size(1, 12).is_err());
        let bytes = std::mem::size_of::<*const ()>() as u32;
        assert!(valid_name_response(0, false, bytes));
        assert!(!valid_name_response(1, false, bytes));
        assert!(!valid_name_response(0, true, bytes));
        assert!(!valid_name_response(0, false, bytes - 1));
    }

    #[test]
    fn route_confirmations_require_the_selected_id_and_name_on_the_live_stream() {
        assert!(usable_format(1, 44100.0));
        for (channels, rate) in [(0, 44100.), (1, 0.), (1, -1.), (1, f64::INFINITY)] {
            assert!(!usable_format(channels, rate));
        }
        assert!(lost_input(2, 2, true, Some(false)));
        assert!(!lost_input(1, 2, true, Some(false)));
        assert!(!lost_input(2, 2, false, Some(false)));
        assert!(!lost_input(2, 2, true, Some(true)));
        assert!(!lost_input(2, 2, true, None));
        assert!(selected(None, || panic!()));
        assert!(selected(Some(3), || Some(3)));
        assert!(!selected(Some(3), || Some(4)));
        assert!(!selected(Some(3), || None));
        assert_eq!(device_id(0, 4, 3), Some(3));
        for (status, bytes, id) in [(0, 0, 3), (1, 4, 3), (0, 4, 0)] {
            assert_eq!(device_id(status, bytes, id), None);
        }
        let choice = Choice::Named("Headset".into());
        assert!(readback(0, 3, Some(3), &choice, "Headset"));
        assert!(!readback(1, 3, Some(3), &choice, "Headset"));
        assert!(!readback(0, 3, Some(4), &choice, "Headset"));
        assert!(!readback(0, 3, Some(3), &choice, "Laptop"));
        assert!(!readback(0, 3, Some(3), &Choice::Default, "Headset"));
    }

    #[test]
    fn inventory_rejects_partial_or_changed_native_buffers_and_skips_output_only_devices() {
        let list = |bytes, status, read| {
            input_list(
                bytes,
                |ids| {
                    assert_eq!(ids.len(), bytes as usize / 4);
                    ids[0] = 7;
                    (status, read)
                },
                |id| Ok(if id == 7 { 4 } else { 0 }),
                |id| Ok(format!("Input {id}")),
            )
        };
        assert!(list(0, 0, 0).unwrap().is_empty());
        assert_eq!(list(8, 0, 8).unwrap(), [("Input 7".into(), 7)]);
        assert_eq!(list(65536, 0, 65536).unwrap().len(), 1);
        for (bytes, status, read) in [(65540, 0, 65540), (7, 0, 7), (8, 1, 8), (8, 0, 4)] {
            assert!(list(bytes, status, read).is_err());
        }
    }
}
