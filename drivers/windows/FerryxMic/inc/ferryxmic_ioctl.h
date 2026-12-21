/*++

Copyright (c) Ferryx contributors. All rights reserved.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    ferryxmic_ioctl.h

Abstract:

    Contract between the FerryxMic capture driver and its user-mode feeder
    (ferryx-rd-host). Shared by kernel and user mode. The Rust client mirrors
    every value below in crates/ferryx-rd/ferryx-rd-host/src/virtual_mic_windows.rs
    and a test there parses this file, so change both together.

    Include <wdm.h> (kernel) or <windows.h> + <winioctl.h> (user) first.

--*/

#ifndef _FERRYXMIC_IOCTL_H_
#define _FERRYXMIC_IOCTL_H_

//
// Device interface class the driver registers on its devnode. Clients find the
// control path with SetupDiGetClassDevs(&GUID_DEVINTERFACE_FERRYXMIC,
// DIGCF_PRESENT | DIGCF_DEVICEINTERFACE).
// {ff51a968-0857-486c-90f2-5d5280dd8bd1}
//
DEFINE_GUID(GUID_DEVINTERFACE_FERRYXMIC,
    0xff51a968, 0x0857, 0x486c, 0x90, 0xf2, 0x5d, 0x52, 0x80, 0xdd, 0x8b, 0xd1);

//
// Root-enumerated hardware ID of the FerryxMic devnode.
//
#define FERRYXMIC_HARDWARE_ID           L"Root\\FerryxMic"

//
// Reference string the control interface is registered with. The driver
// answers create/ioctl/close for this file name itself; every other file
// object belongs to PortCls.
//
#define FERRYXMIC_CONTROL_REFERENCE     L"FerryxMicControl"

//
// Stream format the feeder writes: 48 kHz, mono, 32-bit IEEE float.
//
#define FERRYXMIC_SAMPLE_RATE           48000
#define FERRYXMIC_FRAME_SAMPLES         480                                       // 10 ms
#define FERRYXMIC_FRAME_BYTES           (FERRYXMIC_FRAME_SAMPLES * 4)             // 1920
#define FERRYXMIC_RING_SAMPLES          (FERRYXMIC_SAMPLE_RATE / 5)               // 200 ms

//
// Bumped whenever the driver's behavior or this contract changes. The host
// reports NeedsUpdate when the installed driver is older than the bundled one.
//
#define FERRYXMIC_DRIVER_VERSION        1

#define FERRYXMIC_DEVICE_TYPE           FILE_DEVICE_UNKNOWN

//
// Input: exactly FERRYXMIC_FRAME_BYTES of little-endian f32 samples.
// Any other input length fails with STATUS_INVALID_BUFFER_SIZE.
// NaN/Inf samples are written as silence and samples are clamped to [-1, 1].
// When the ring is full the oldest samples are dropped.
//
#define IOCTL_FERRYXMIC_WRITE \
    CTL_CODE(FERRYXMIC_DEVICE_TYPE, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA)

//
// Output: one ULONG, FERRYXMIC_DRIVER_VERSION. An output buffer shorter than
// sizeof(ULONG) fails with STATUS_BUFFER_TOO_SMALL.
//
#define IOCTL_FERRYXMIC_VERSION \
    CTL_CODE(FERRYXMIC_DEVICE_TYPE, 0x801, METHOD_BUFFERED, FILE_READ_DATA)

#endif // _FERRYXMIC_IOCTL_H_
