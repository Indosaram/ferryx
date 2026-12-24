/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    ferryxmic.h

Abstract:

    Common declarations for the FerryxMic virtual microphone. Derived from
    sysvad.h and common.h of the Windows-driver-samples SysVAD sample (see
    UPSTREAM.txt), trimmed to one WaveRT capture endpoint without WDF, audio
    modules, offload, keyword detection or sideband devices.

--*/

#ifndef _FERRYXMIC_H_
#define _FERRYXMIC_H_

#include <portcls.h>
#include <stdunk.h>
#include <ksdebug.h>
#include <ntintsafe.h>
#include <ntstrsafe.h>
#include "NewDelete.h"
#include "..\inc\ferryxmic_ioctl.h"

#define FERRYXMIC_POOLTAG               'MxrF'

#define DPF                             _DbgPrintF
#define D_TERSE                         DEBUGLVL_TERSE
#define D_ERROR                         DEBUGLVL_ERROR
#define D_VERBOSE                       DEBUGLVL_VERBOSE

#ifndef SIZEOF_ARRAY
#define SIZEOF_ARRAY(ar)                (sizeof(ar) / sizeof((ar)[0]))
#endif

#define HNSTIME_PER_MILLISECOND         10000

#define SAFE_RELEASE(p) { if (p) { (p)->Release(); (p) = NULL; } }

// Pin ids of the wave filter.
#define KSPIN_WAVE_BRIDGE               0
#define KSPIN_WAVEIN_HOST               1
// Node ids of the wave filter.
#define KSNODE_WAVE_ADC                 0
// Pin ids of the topology filter.
#define KSPIN_TOPO_MIC_ELEMENTS         0
#define KSPIN_TOPO_BRIDGE               1

//
// Name GUID of the microphone pin. FerryxMic.inx maps it under
// MediaCategories to "Ferryx Microphone", which becomes the endpoint name.
// {17c446c5-92eb-431d-a8a5-72c5d9fb8c9c}
//
DEFINE_GUID(FERRYXMIC_PIN_NAME,
    0x17c446c5, 0x92eb, 0x431d, 0xa8, 0xa5, 0x72, 0xc5, 0xd9, 0xfb, 0x8c, 0x9c);

// Subdevice names; they must match the interface sections of FerryxMic.inx.
#define FERRYXMIC_WAVE_NAME             L"WaveFerryxMic"
#define FERRYXMIC_TOPO_NAME             L"TopologyFerryxMic"

// One capture stream: the shared-mode audio engine, or one exclusive client.
#define FERRYXMIC_MAX_INPUT_STREAMS     1

//
// Ring of sanitized f32 sample bit patterns between the IOCTL writer
// (PASSIVE_LEVEL) and the WaveRT stream copy (DISPATCH_LEVEL). Kernel code
// never touches floating-point registers: conversion is integer-only, so
// neither x64 nor ARM64 needs an extended-state save.
//
class CFerryxMicRing
{
public:
    VOID Init();
    // Writes FERRYXMIC_FRAME_SAMPLES samples. Drops the oldest when full.
    VOID WriteFrame(_In_reads_(FERRYXMIC_FRAME_SAMPLES) const ULONG* SampleBits);
    // Fills Count frames of the given format; silence where the ring is empty.
    VOID ReadInto(_Out_writes_bytes_(Count * BytesPerSample) BYTE* Dest,
                  _In_ ULONG Count,
                  _In_ ULONG BytesPerSample);
    VOID Reset();

    static ULONG SanitizeSampleBits(_In_ ULONG Bits);
    static SHORT SampleBitsToPcm16(_In_ ULONG Bits);

private:
    KSPIN_LOCK  m_Lock;
    ULONG       m_Read;
    ULONG       m_Count;
    ULONG       m_Samples[FERRYXMIC_RING_SAMPLES];
};

extern CFerryxMicRing g_FerryxMicRing;

//
// Miniport factories (minwavert.cpp, mintopo.cpp).
//
NTSTATUS
CreateFerryxMicWaveMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_FLAGS PoolFlags
    );

NTSTATUS
CreateFerryxMicTopoMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_FLAGS PoolFlags
    );

#endif // _FERRYXMIC_H_
