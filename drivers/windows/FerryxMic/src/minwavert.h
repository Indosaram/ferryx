/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    minwavert.h

Abstract:

    WaveRT miniport and stream for the FerryxMic capture endpoint. Derived from
    SysVAD EndpointsCommon/minwavert.h and minwavertstream.h: one capture pin,
    timer-emulated DMA, samples sourced from the IOCTL-fed ring instead of the
    sample's tone generator.

--*/

#ifndef _FERRYXMIC_MINWAVERT_H_
#define _FERRYXMIC_MINWAVERT_H_

#include "ferryxmic.h"

typedef struct _NotificationListEntry
{
    LIST_ENTRY  ListEntry;
    PKEVENT     NotificationEvent;
} NotificationListEntry;

EXT_CALLBACK TimerNotifyRT;

class CMiniportWaveRT :
    public IMiniportWaveRT,
    public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    DEFINE_STD_CONSTRUCTOR(CMiniportWaveRT);
    ~CMiniportWaveRT();

    IMP_IMiniportWaveRT;
};
typedef CMiniportWaveRT* PCMiniportWaveRT;

class CMiniportWaveRTStream :
    public IMiniportWaveRTStreamNotification,
    public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    DEFINE_STD_CONSTRUCTOR(CMiniportWaveRTStream);
    ~CMiniportWaveRTStream();

    IMP_IMiniportWaveRTStream;
    IMP_IMiniportWaveRTStreamNotification;

    NTSTATUS Init(
        _In_ PCMiniportWaveRT   Miniport,
        _In_ PPORTWAVERTSTREAM  PortStream,
        _In_ PWAVEFORMATEX      Format
        );

    friend EXT_CALLBACK TimerNotifyRT;

private:
    VOID UpdatePosition(_In_ LARGE_INTEGER ilQPC);
    VOID WriteBytes(_In_ ULONG ByteDisplacement);

    PCMiniportWaveRT    m_pMiniport;
    PPORTWAVERTSTREAM   m_pPortStream;
    LIST_ENTRY          m_NotificationList;
    PEX_TIMER           m_pNotificationTimer;
    ULONG               m_ulNotificationIntervalMs;
    ULONG               m_ulNotificationsPerBuffer;
    ULONG               m_ulDmaBufferSize;
    BYTE*               m_pDmaBuffer;
    KSSTATE             m_KsState;
    KSPIN_LOCK          m_PositionSpinLock;
    ULONGLONG           m_ullPlayPosition;
    ULONGLONG           m_ullWritePosition;
    ULONGLONG           m_ullLinearPosition;
    ULONGLONG           m_ullDmaTimeStamp;
    LARGE_INTEGER       m_ullPerformanceCounterFrequency;
    ULONGLONG           m_hnsElapsedTimeCarryForward;
    ULONGLONG           m_ullLastDPCTimeStamp;
    ULONGLONG           m_hnsDPCTimeCarryForward;
    ULONG               m_byteDisplacementCarryForward;
    ULONG               m_ulDmaMovementRate;
    ULONG               m_ulBytesPerSample;
};
typedef CMiniportWaveRTStream* PCMiniportWaveRTStream;

#endif // _FERRYXMIC_MINWAVERT_H_
