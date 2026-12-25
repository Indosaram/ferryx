use crate::AudioError;
use cpal::{
    traits::{DeviceTrait, HostTrait},
    Device,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Input,
    Output,
}

fn device_error(error: impl std::fmt::Display) -> AudioError {
    AudioError::Device(error.to_string())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn name(device: &Device) -> Result<String, AudioError> {
    device
        .description()
        .map(|description| description.name().to_owned())
        .map_err(device_error)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn list(direction: Direction) -> Result<Vec<Device>, AudioError> {
    let host = cpal::default_host();
    match direction {
        Direction::Input => host.input_devices().map(Iterator::collect),
        Direction::Output => host.output_devices().map(Iterator::collect),
    }
    .map_err(device_error)
}

// cpal answers these on macOS by creating an AudioUnit on each device, input-enabled for the
// name and the input list, and macOS counts that as microphone use: it asks the user for access.
// CoreAudio properties answer the same questions without it.
#[cfg(target_os = "macos")]
pub(crate) use hal::{list, name};

#[cfg(target_os = "macos")]
mod hal {
    use super::{device_error, Device, DeviceTrait, Direction, HostTrait};
    use crate::AudioError;
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }

    const SYSTEM_OBJECT: u32 = 1;
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");
    const SCOPE_INPUT: u32 = fourcc(b"inpt");
    const SCOPE_OUTPUT: u32 = fourcc(b"outp");
    const TRANSLATE_UID_TO_DEVICE: u32 = fourcc(b"uidd");
    const STREAMS: u32 = fourcc(b"stm#");
    /// `kAudioDevicePropertyDeviceNameCFString`, the name cpal reports.
    const DEVICE_NAME: u32 = fourcc(b"lnam");

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }

    fn address(selector: u32, scope: u32) -> PropertyAddress {
        PropertyAddress {
            selector,
            scope,
            element: 0,
        }
    }

    fn object_id(device: &Device) -> Result<u32, AudioError> {
        let uid = CFString::new(&device.id().map_err(device_error)?.1);
        let uid_ref: CFStringRef = uid.as_concrete_TypeRef();
        let mut object = 0_u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: the qualifier is one CFStringRef kept alive by `uid`, and the output is a
        // live AudioObjectID of the size passed.
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &address(TRANSLATE_UID_TO_DEVICE, SCOPE_GLOBAL),
                size_of::<CFStringRef>() as u32,
                ptr::from_ref(&uid_ref).cast(),
                &mut size,
                ptr::from_mut(&mut object).cast(),
            )
        };
        if status != 0 || object == 0 {
            return Err(AudioError::Device("audio device is gone".into()));
        }
        Ok(object)
    }

    pub(crate) fn name(device: &Device) -> Result<String, AudioError> {
        let object = object_id(device)?;
        let mut value: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as u32;
        // SAFETY: the output is one CFStringRef slot of the size passed.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &address(DEVICE_NAME, SCOPE_OUTPUT),
                0,
                ptr::null(),
                &mut size,
                ptr::from_mut(&mut value).cast(),
            )
        };
        if status != 0 || value.is_null() {
            return Err(AudioError::Device(format!(
                "reading the audio device name failed ({status})"
            )));
        }
        // SAFETY: the HAL hands out the name retained for the caller.
        Ok(unsafe { CFString::wrap_under_create_rule(value) }.to_string())
    }

    fn has_streams(device: &Device, scope: u32) -> bool {
        let Ok(object) = object_id(device) else {
            return false;
        };
        let mut size = 0_u32;
        // SAFETY: the output is a live u32.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object,
                &address(STREAMS, scope),
                0,
                ptr::null(),
                &mut size,
            )
        };
        status == 0 && size > 0
    }

    pub(crate) fn list(direction: Direction) -> Result<Vec<Device>, AudioError> {
        let scope = match direction {
            Direction::Input => SCOPE_INPUT,
            Direction::Output => SCOPE_OUTPUT,
        };
        Ok(cpal::default_host()
            .devices()
            .map_err(device_error)?
            .filter(|device| has_streams(device, scope))
            .collect())
    }
}
