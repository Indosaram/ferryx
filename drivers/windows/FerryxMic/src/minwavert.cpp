/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    minwavert.cpp

Abstract:

    WaveRT miniport for the FerryxMic capture endpoint. Derived from SysVAD
    EndpointsCommon/minwavert.cpp and TabletAudioSample/micinwavtable.h,
    reduced to one 48 kHz mono capture pin (16-bit PCM and 32-bit float).

--*/

#include "minwavert.h"

//
// Wave filter tables (from micinwavtable.h).
//
static KSDATARANGE FerryxMicWaveBridgeRanges[] =
{
    {
        sizeof(KSDATARANGE),
        0,
        0,
        0,
        STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
        STATICGUIDOF(KSDATAFORMAT_SUBTYPE_ANALOG),
        STATICGUIDOF(KSDATAFORMAT_SPECIFIER_NONE)
    }
};

static PKSDATARANGE FerryxMicWaveBridgeRangePointers[] =
{
    &FerryxMicWaveBridgeRanges[0]
};

static KSDATARANGE_AUDIO FerryxMicWaveStreamRanges[] =
{
    {
        {
            sizeof(KSDATARANGE_AUDIO),
            0,
            0,
            0,
            STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
            STATICGUIDOF(KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
            STATICGUIDOF(KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
        },
        1,                          // MaximumChannels
        32,                         // MinimumBitsPerSample
        32,                         // MaximumBitsPerSample
        FERRYXMIC_SAMPLE_RATE,      // MinimumSampleFrequency
        FERRYXMIC_SAMPLE_RATE       // MaximumSampleFrequency
    },
    {
        {
            sizeof(KSDATARANGE_AUDIO),
            0,
            0,
            0,
            STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
            STATICGUIDOF(KSDATAFORMAT_SUBTYPE_PCM),
            STATICGUIDOF(KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
        },
        1,
        16,
        16,
        FERRYXMIC_SAMPLE_RATE,
        FERRYXMIC_SAMPLE_RATE
    }
};

static PKSDATARANGE FerryxMicWaveStreamRangePointers[] =
{
    PKSDATARANGE(&FerryxMicWaveStreamRanges[0]),
    PKSDATARANGE(&FerryxMicWaveStreamRanges[1])
};

static PCPIN_DESCRIPTOR FerryxMicWavePins[] =
{
    // KSPIN_WAVE_BRIDGE
    {
        0,
        0,
        0,
        NULL,
        {
            0,
            NULL,
            0,
            NULL,
            SIZEOF_ARRAY(FerryxMicWaveBridgeRangePointers),
            FerryxMicWaveBridgeRangePointers,
            KSPIN_DATAFLOW_IN,
            KSPIN_COMMUNICATION_NONE,
            &KSCATEGORY_AUDIO,
            NULL,
            0
        }
    },
    // KSPIN_WAVEIN_HOST
    {
        FERRYXMIC_MAX_INPUT_STREAMS,
        FERRYXMIC_MAX_INPUT_STREAMS,
        0,
        NULL,
        {
            0,
            NULL,
            0,
            NULL,
            SIZEOF_ARRAY(FerryxMicWaveStreamRangePointers),
            FerryxMicWaveStreamRangePointers,
            KSPIN_DATAFLOW_OUT,
            KSPIN_COMMUNICATION_SINK,
            &KSCATEGORY_AUDIO,
            &KSAUDFNAME_RECORDING_CONTROL,
            0
        }
    }
};

static PCNODE_DESCRIPTOR FerryxMicWaveNodes[] =
{
    {
        0,
        NULL,
        &KSNODETYPE_ADC,
        NULL
    }
};

static PCCONNECTION_DESCRIPTOR FerryxMicWaveConnections[] =
{
    { PCFILTER_NODE,    KSPIN_WAVE_BRIDGE,  KSNODE_WAVE_ADC,    1 },
    { KSNODE_WAVE_ADC,  0,                  PCFILTER_NODE,      KSPIN_WAVEIN_HOST },
};

static PCFILTER_DESCRIPTOR FerryxMicWaveFilterDescriptor =
{
    0,                                          // Version
    NULL,                                       // AutomationTable
    sizeof(PCPIN_DESCRIPTOR),                   // PinSize
    SIZEOF_ARRAY(FerryxMicWavePins),            // PinCount
    FerryxMicWavePins,                          // Pins
    sizeof(PCNODE_DESCRIPTOR),                  // NodeSize
    SIZEOF_ARRAY(FerryxMicWaveNodes),           // NodeCount
    FerryxMicWaveNodes,                         // Nodes
    SIZEOF_ARRAY(FerryxMicWaveConnections),     // ConnectionCount
    FerryxMicWaveConnections,                   // Connections
    0,                                          // CategoryCount
    NULL                                        // Categories: defaults
};

//
// Accepts 48 kHz mono as 32-bit IEEE float or 16-bit PCM, either as a plain
// WAVEFORMATEX or as WAVEFORMATEXTENSIBLE. Returns the bytes per sample, or 0.
//
#pragma code_seg("PAGE")
static ULONG
FerryxMicBytesPerSample(_In_ PKSDATAFORMAT DataFormat)
{
    PAGED_CODE();

    if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEX) ||
        !IsEqualGUIDAligned(DataFormat->MajorFormat, KSDATAFORMAT_TYPE_AUDIO) ||
        !IsEqualGUIDAligned(DataFormat->Specifier, KSDATAFORMAT_SPECIFIER_WAVEFORMATEX))
    {
        return 0;
    }

    PWAVEFORMATEX wfx = &((PKSDATAFORMAT_WAVEFORMATEX)DataFormat)->WaveFormatEx;
    if (wfx->nChannels != 1 || wfx->nSamplesPerSec != FERRYXMIC_SAMPLE_RATE)
    {
        return 0;
    }

    BOOLEAN isFloat;
    switch (wfx->wFormatTag)
    {
    case WAVE_FORMAT_PCM:
        isFloat = FALSE;
        break;
    case WAVE_FORMAT_IEEE_FLOAT:
        isFloat = TRUE;
        break;
    case WAVE_FORMAT_EXTENSIBLE:
    {
        if (DataFormat->FormatSize < sizeof(KSDATAFORMAT) + sizeof(WAVEFORMATEXTENSIBLE) ||
            wfx->cbSize < sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX))
        {
            return 0;
        }
        PWAVEFORMATEXTENSIBLE wfxt = (PWAVEFORMATEXTENSIBLE)wfx;
        if (IsEqualGUIDAligned(wfxt->SubFormat, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT))
        {
            isFloat = TRUE;
        }
        else if (IsEqualGUIDAligned(wfxt->SubFormat, KSDATAFORMAT_SUBTYPE_PCM))
        {
            isFloat = FALSE;
        }
        else
        {
            return 0;
        }
        if (wfxt->Samples.wValidBitsPerSample != wfx->wBitsPerSample)
        {
            return 0;
        }
        break;
    }
    default:
        return 0;
    }

    ULONG bytes = isFloat ? 4 : 2;
    if (wfx->wBitsPerSample != bytes * 8 ||
        wfx->nBlockAlign != bytes ||
        wfx->nAvgBytesPerSec != FERRYXMIC_SAMPLE_RATE * bytes)
    {
        return 0;
    }
    return bytes;
}

//=============================================================================
#pragma code_seg("PAGE")
NTSTATUS
CreateFerryxMicWaveMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_FLAGS PoolFlags
    )
{
    PAGED_CODE();

    CMiniportWaveRT* obj = new (PoolFlags, FERRYXMIC_POOLTAG) CMiniportWaveRT(UnknownOuter);
    if (NULL == obj)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    obj->AddRef();
    *Unknown = reinterpret_cast<IUnknown*>(static_cast<IMiniportWaveRT*>(obj));
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
CMiniportWaveRT::~CMiniportWaveRT()
{
    PAGED_CODE();
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::NonDelegatingQueryInterface(
    _In_ REFIID Interface,
    _COM_Outptr_ PVOID* Object
    )
{
    PAGED_CODE();

    if (IsEqualGUIDAligned(Interface, IID_IUnknown))
    {
        *Object = PVOID(PUNKNOWN(PMINIPORTWAVERT(this)));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniport))
    {
        *Object = PVOID(PMINIPORT(this));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniportWaveRT))
    {
        *Object = PVOID(PMINIPORTWAVERT(this));
    }
    else
    {
        *Object = NULL;
        return STATUS_INVALID_PARAMETER;
    }

    PUNKNOWN(*Object)->AddRef();
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::Init(
    _In_ PUNKNOWN       UnknownAdapter,
    _In_ PRESOURCELIST  ResourceList,
    _In_ PPORTWAVERT    Port
    )
{
    UNREFERENCED_PARAMETER(UnknownAdapter);
    UNREFERENCED_PARAMETER(ResourceList);
    UNREFERENCED_PARAMETER(Port);

    PAGED_CODE();
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::GetDescription(
    _Out_ PPCFILTER_DESCRIPTOR* OutFilterDescriptor
    )
{
    PAGED_CODE();

    *OutFilterDescriptor = &FerryxMicWaveFilterDescriptor;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::DataRangeIntersection(
    _In_ ULONG          PinId,
    _In_ PKSDATARANGE   ClientDataRange,
    _In_ PKSDATARANGE   MyDataRange,
    _In_ ULONG          OutputBufferLength,
    _Out_writes_bytes_to_opt_(OutputBufferLength, *ResultantFormatLength) PVOID ResultantFormat,
    _Out_ PULONG        ResultantFormatLength
    )
{
    UNREFERENCED_PARAMETER(PinId);
    UNREFERENCED_PARAMETER(ClientDataRange);
    UNREFERENCED_PARAMETER(MyDataRange);
    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(ResultantFormat);
    UNREFERENCED_PARAMETER(ResultantFormatLength);

    PAGED_CODE();

    // PortCls' default intersection handles plain KSDATARANGE_AUDIO ranges.
    return STATUS_NOT_IMPLEMENTED;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::GetDeviceDescription(
    _Out_ PDEVICE_DESCRIPTION DmaDeviceDescription
    )
{
    PAGED_CODE();

    RtlZeroMemory(DmaDeviceDescription, sizeof(DEVICE_DESCRIPTION));
    DmaDeviceDescription->Master = TRUE;
    DmaDeviceDescription->ScatterGather = TRUE;
    DmaDeviceDescription->Dma32BitAddresses = TRUE;
    DmaDeviceDescription->InterfaceType = PCIBus;
    DmaDeviceDescription->MaximumLength = 0xFFFFFFFE;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRT::NewStream(
    _Out_ PMINIPORTWAVERTSTREAM*    OutStream,
    _In_  PPORTWAVERTSTREAM         PortStream,
    _In_  ULONG                     Pin,
    _In_  BOOLEAN                   Capture,
    _In_  PKSDATAFORMAT             DataFormat
    )
{
    PAGED_CODE();

    *OutStream = NULL;

    if (Pin != KSPIN_WAVEIN_HOST || !Capture)
    {
        return STATUS_INVALID_PARAMETER;
    }
    if (FerryxMicBytesPerSample(DataFormat) == 0)
    {
        return STATUS_NO_MATCH;
    }

    CMiniportWaveRTStream* stream = new (POOL_FLAG_NON_PAGED, FERRYXMIC_POOLTAG) CMiniportWaveRTStream(NULL);
    if (NULL == stream)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    stream->AddRef();
    NTSTATUS ntStatus = stream->Init(
        this,
        PortStream,
        &((PKSDATAFORMAT_WAVEFORMATEX)DataFormat)->WaveFormatEx);
    if (NT_SUCCESS(ntStatus))
    {
        *OutStream = PMINIPORTWAVERTSTREAM(stream);
        (*OutStream)->AddRef();
    }
    stream->Release();
    return ntStatus;
}

//=============================================================================
// CMiniportWaveRTStream (from minwavertstream.cpp)
//=============================================================================

#pragma code_seg("PAGE")
CMiniportWaveRTStream::~CMiniportWaveRTStream()
{
    PAGED_CODE();

    if (m_pNotificationTimer)
    {
        ExDeleteTimer(m_pNotificationTimer, TRUE, TRUE, NULL);
        m_pNotificationTimer = NULL;
    }
    // Wait for a DPC that was already queued before the cancel.
    KeFlushQueuedDpcs();

    while (!IsListEmpty(&m_NotificationList))
    {
        PLIST_ENTRY le = RemoveHeadList(&m_NotificationList);
        NotificationListEntry* entry = CONTAINING_RECORD(le, NotificationListEntry, ListEntry);
        ExFreePoolWithTag(entry, FERRYXMIC_POOLTAG);
    }

    SAFE_RELEASE(m_pMiniport);
}

#pragma code_seg("PAGE")
NTSTATUS
CMiniportWaveRTStream::Init(
    _In_ PCMiniportWaveRT   Miniport,
    _In_ PPORTWAVERTSTREAM  PortStream,
    _In_ PWAVEFORMATEX      Format
    )
{
    PAGED_CODE();

    m_pMiniport = NULL;
    m_pPortStream = PortStream;
    InitializeListHead(&m_NotificationList);
    m_pNotificationTimer = NULL;
    m_ulNotificationIntervalMs = 0;
    m_ulNotificationsPerBuffer = 0;
    m_ulDmaBufferSize = 0;
    m_pDmaBuffer = NULL;
    m_KsState = KSSTATE_STOP;
    KeInitializeSpinLock(&m_PositionSpinLock);
    m_ullPlayPosition = 0;
    m_ullWritePosition = 0;
    m_ullLinearPosition = 0;
    m_ullDmaTimeStamp = 0;
    m_ullPerformanceCounterFrequency.QuadPart = 0;
    m_hnsElapsedTimeCarryForward = 0;
    m_ullLastDPCTimeStamp = 0;
    m_hnsDPCTimeCarryForward = 0;
    m_byteDisplacementCarryForward = 0;
    m_ulDmaMovementRate = Format->nAvgBytesPerSec;
    m_ulBytesPerSample = Format->nBlockAlign;

    m_pNotificationTimer = ExAllocateTimer(TimerNotifyRT, this, EX_TIMER_HIGH_RESOLUTION);
    if (NULL == m_pNotificationTimer)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    m_pMiniport = Miniport;
    m_pMiniport->AddRef();
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::NonDelegatingQueryInterface(
    _In_ REFIID Interface,
    _COM_Outptr_ PVOID* Object
    )
{
    PAGED_CODE();

    if (IsEqualGUIDAligned(Interface, IID_IUnknown))
    {
        *Object = PVOID(PUNKNOWN(PMINIPORTWAVERTSTREAM(this)));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniportWaveRTStream))
    {
        *Object = PVOID(PMINIPORTWAVERTSTREAM(this));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniportWaveRTStreamNotification))
    {
        *Object = PVOID(PMINIPORTWAVERTSTREAMNOTIFICATION(this));
    }
    else
    {
        *Object = NULL;
        return STATUS_INVALID_PARAMETER;
    }

    PUNKNOWN(*Object)->AddRef();
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::AllocateBufferWithNotification(
    _In_  ULONG                 NotificationCount,
    _In_  ULONG                 RequestedSize,
    _Out_ PMDL*                 AudioBufferMdl,
    _Out_ ULONG*                ActualSize,
    _Out_ ULONG*                OffsetFromFirstPage,
    _Out_ MEMORY_CACHING_TYPE*  CacheType
    )
{
    PAGED_CODE();

    if (RequestedSize == 0 || RequestedSize < m_ulBytesPerSample)
    {
        return STATUS_UNSUCCESSFUL;
    }
    if (NotificationCount == 0 || RequestedSize % NotificationCount != 0)
    {
        return STATUS_INVALID_PARAMETER;
    }

    RequestedSize -= RequestedSize % m_ulBytesPerSample;

    PHYSICAL_ADDRESS highAddress;
    highAddress.HighPart = 0;
    highAddress.LowPart = MAXULONG;

    PMDL bufferMdl = m_pPortStream->AllocatePagesForMdl(highAddress, RequestedSize);
    if (NULL == bufferMdl)
    {
        return STATUS_UNSUCCESSFUL;
    }

    m_pDmaBuffer = (BYTE*)m_pPortStream->MapAllocatedPages(bufferMdl, MmCached);
    if (NULL == m_pDmaBuffer)
    {
        m_pPortStream->FreePagesFromMdl(bufferMdl);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    m_ulNotificationsPerBuffer = NotificationCount;
    m_ulDmaBufferSize = RequestedSize;
    m_ulNotificationIntervalMs = ((RequestedSize * 1000) / m_ulDmaMovementRate) / NotificationCount;

    *AudioBufferMdl = bufferMdl;
    *ActualSize = RequestedSize;
    *OffsetFromFirstPage = 0;
    *CacheType = MmCached;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(VOID)
CMiniportWaveRTStream::FreeBufferWithNotification(
    _In_ PMDL   Mdl,
    _In_ ULONG  Size
    )
{
    UNREFERENCED_PARAMETER(Size);
    PAGED_CODE();

    if (Mdl != NULL)
    {
        if (m_pDmaBuffer != NULL)
        {
            m_pPortStream->UnmapAllocatedPages(m_pDmaBuffer, Mdl);
            m_pDmaBuffer = NULL;
        }
        m_pPortStream->FreePagesFromMdl(Mdl);
    }
    m_ulDmaBufferSize = 0;
    m_ulNotificationsPerBuffer = 0;
    m_ulNotificationIntervalMs = 0;
}

// Non-paged: runs under m_PositionSpinLock.
#pragma code_seg()
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::RegisterNotificationEvent(
    _In_ PKEVENT NotificationEvent
    )
{

    NotificationListEntry* entry = (NotificationListEntry*)ExAllocatePool2(
        POOL_FLAG_NON_PAGED, sizeof(NotificationListEntry), FERRYXMIC_POOLTAG);
    if (NULL == entry)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    entry->NotificationEvent = NotificationEvent;

    KIRQL oldIrql;
    KeAcquireSpinLock(&m_PositionSpinLock, &oldIrql);
    for (PLIST_ENTRY le = m_NotificationList.Flink; le != &m_NotificationList; le = le->Flink)
    {
        if (CONTAINING_RECORD(le, NotificationListEntry, ListEntry)->NotificationEvent == NotificationEvent)
        {
            KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);
            ExFreePoolWithTag(entry, FERRYXMIC_POOLTAG);
            return STATUS_UNSUCCESSFUL;
        }
    }
    InsertTailList(&m_NotificationList, &entry->ListEntry);
    KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);
    return STATUS_SUCCESS;
}

// Non-paged: runs under m_PositionSpinLock.
#pragma code_seg()
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::UnregisterNotificationEvent(
    _In_ PKEVENT NotificationEvent
    )
{

    NotificationListEntry* found = NULL;
    KIRQL oldIrql;
    KeAcquireSpinLock(&m_PositionSpinLock, &oldIrql);
    for (PLIST_ENTRY le = m_NotificationList.Flink; le != &m_NotificationList; le = le->Flink)
    {
        NotificationListEntry* entry = CONTAINING_RECORD(le, NotificationListEntry, ListEntry);
        if (entry->NotificationEvent == NotificationEvent)
        {
            RemoveEntryList(le);
            found = entry;
            break;
        }
    }
    KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);

    if (NULL == found)
    {
        return STATUS_NOT_FOUND;
    }
    ExFreePoolWithTag(found, FERRYXMIC_POOLTAG);
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::GetClockRegister(
    _Out_ PKSRTAUDIO_HWREGISTER Register
    )
{
    UNREFERENCED_PARAMETER(Register);
    PAGED_CODE();
    return STATUS_NOT_IMPLEMENTED;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::GetPositionRegister(
    _Out_ PKSRTAUDIO_HWREGISTER Register
    )
{
    UNREFERENCED_PARAMETER(Register);
    PAGED_CODE();
    return STATUS_NOT_IMPLEMENTED;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(VOID)
CMiniportWaveRTStream::GetHWLatency(
    _Out_ PKSRTAUDIO_HWLATENCY Latency
    )
{
    PAGED_CODE();

    Latency->ChipsetDelay = 0;
    Latency->CodecDelay = 0;
    Latency->FifoSize = 0;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(VOID)
CMiniportWaveRTStream::FreeAudioBuffer(
    _In_opt_ PMDL   Mdl,
    _In_     ULONG  Size
    )
{
    UNREFERENCED_PARAMETER(Size);
    PAGED_CODE();

    if (Mdl != NULL)
    {
        if (m_pDmaBuffer != NULL)
        {
            m_pPortStream->UnmapAllocatedPages(m_pDmaBuffer, Mdl);
            m_pDmaBuffer = NULL;
        }
        m_pPortStream->FreePagesFromMdl(Mdl);
    }
    m_ulDmaBufferSize = 0;
    m_ulNotificationsPerBuffer = 0;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::AllocateAudioBuffer(
    _In_  ULONG                 RequestedSize,
    _Out_ PMDL*                 AudioBufferMdl,
    _Out_ ULONG*                ActualSize,
    _Out_ ULONG*                OffsetFromFirstPage,
    _Out_ MEMORY_CACHING_TYPE*  CacheType
    )
{
    PAGED_CODE();

    if (RequestedSize == 0 || RequestedSize < m_ulBytesPerSample)
    {
        return STATUS_UNSUCCESSFUL;
    }

    RequestedSize -= RequestedSize % m_ulBytesPerSample;

    PHYSICAL_ADDRESS highAddress;
    highAddress.HighPart = 0;
    highAddress.LowPart = MAXULONG;

    PMDL bufferMdl = m_pPortStream->AllocatePagesForMdl(highAddress, RequestedSize);
    if (NULL == bufferMdl)
    {
        return STATUS_UNSUCCESSFUL;
    }

    m_pDmaBuffer = (BYTE*)m_pPortStream->MapAllocatedPages(bufferMdl, MmCached);
    if (NULL == m_pDmaBuffer)
    {
        m_pPortStream->FreePagesFromMdl(bufferMdl);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    m_ulDmaBufferSize = RequestedSize;
    m_ulNotificationsPerBuffer = 0;

    *AudioBufferMdl = bufferMdl;
    *ActualSize = RequestedSize;
    *OffsetFromFirstPage = 0;
    *CacheType = MmCached;
    return STATUS_SUCCESS;
}

#pragma code_seg()
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::GetPosition(
    _Out_ KSAUDIO_POSITION* Position
    )
{
    KIRQL oldIrql;
    KeAcquireSpinLock(&m_PositionSpinLock, &oldIrql);

    if (m_KsState == KSSTATE_RUN)
    {
        UpdatePosition(KeQueryPerformanceCounter(NULL));
    }
    Position->PlayOffset = m_ullPlayPosition;
    Position->WriteOffset = m_ullWritePosition;

    KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);
    return STATUS_SUCCESS;
}

#pragma code_seg()
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::SetState(
    _In_ KSSTATE State
    )
{
    KIRQL oldIrql;

    switch (State)
    {
    case KSSTATE_STOP:
        KeAcquireSpinLock(&m_PositionSpinLock, &oldIrql);
        m_ullPlayPosition = 0;
        m_ullWritePosition = 0;
        m_ullLinearPosition = 0;
        KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);
        break;

    case KSSTATE_ACQUIRE:
        break;

    case KSSTATE_PAUSE:
        if (m_KsState > KSSTATE_PAUSE)
        {
            // Run -> Pause
            if (m_ulNotificationIntervalMs > 0)
            {
                ExCancelTimer(m_pNotificationTimer, NULL);
                KeFlushQueuedDpcs();

                if (m_ullLastDPCTimeStamp > 0)
                {
                    LARGE_INTEGER qpc = KeQueryPerformanceCounter(NULL);
                    LONGLONG hnsCurrentTime = KSCONVERT_PERFORMANCE_TIME(m_ullPerformanceCounterFrequency.QuadPart, qpc);
                    m_hnsDPCTimeCarryForward = hnsCurrentTime - m_ullLastDPCTimeStamp + m_hnsDPCTimeCarryForward;
                }
            }

            KeAcquireSpinLock(&m_PositionSpinLock, &oldIrql);
            UpdatePosition(KeQueryPerformanceCounter(NULL));
            KeReleaseSpinLock(&m_PositionSpinLock, oldIrql);
        }
        break;

    case KSSTATE_RUN:
    {
        // A capture that starts now must not hear audio queued while nobody
        // was listening: start from an empty ring.
        if (m_KsState < KSSTATE_RUN)
        {
            g_FerryxMicRing.Reset();
        }

        LARGE_INTEGER qpc = KeQueryPerformanceCounter(&m_ullPerformanceCounterFrequency);
        m_ullLastDPCTimeStamp = m_ullDmaTimeStamp = KSCONVERT_PERFORMANCE_TIME(m_ullPerformanceCounterFrequency.QuadPart, qpc);

        if (m_ulNotificationIntervalMs > 0)
        {
            // 1 ms timer emulates the DMA engine; notifications go out only
            // once per notification interval.
            ExSetTimer(m_pNotificationTimer, (-1) * HNSTIME_PER_MILLISECOND, HNSTIME_PER_MILLISECOND, NULL);
        }
        break;
    }
    }

    m_KsState = State;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportWaveRTStream::SetFormat(
    _In_ KSDATAFORMAT* DataFormat
    )
{
    UNREFERENCED_PARAMETER(DataFormat);
    PAGED_CODE();
    return STATUS_NOT_SUPPORTED;
}

//
// Caller holds m_PositionSpinLock.
//
#pragma code_seg()
VOID
CMiniportWaveRTStream::UpdatePosition(
    _In_ LARGE_INTEGER ilQPC
    )
{
    if (m_ulDmaBufferSize == 0 || m_pDmaBuffer == NULL)
    {
        return;
    }

    LONGLONG hnsCurrentTime = KSCONVERT_PERFORMANCE_TIME(m_ullPerformanceCounterFrequency.QuadPart, ilQPC);

    ULONG timeElapsedInMS = (ULONG)((hnsCurrentTime - m_ullDmaTimeStamp + m_hnsElapsedTimeCarryForward) / 10000);
    m_hnsElapsedTimeCarryForward = (hnsCurrentTime - m_ullDmaTimeStamp + m_hnsElapsedTimeCarryForward) % 10000;

    ULONG byteDisplacement = ((m_ulDmaMovementRate * timeElapsedInMS) + m_byteDisplacementCarryForward) / 1000;
    m_byteDisplacementCarryForward = ((m_ulDmaMovementRate * timeElapsedInMS) + m_byteDisplacementCarryForward) % 1000;

    // Never produce more than one buffer of fresh data in one step.
    if (byteDisplacement > m_ulDmaBufferSize)
    {
        byteDisplacement = m_ulDmaBufferSize;
    }
    byteDisplacement -= byteDisplacement % m_ulBytesPerSample;

    WriteBytes(byteDisplacement);

    m_ullPlayPosition = m_ullWritePosition = (m_ullWritePosition + byteDisplacement) % m_ulDmaBufferSize;
    m_ullLinearPosition += byteDisplacement;
    m_ullDmaTimeStamp = hnsCurrentTime;
}

//
// Copies ByteDisplacement bytes of captured audio from the ring into the
// cyclic buffer at the current linear position. Caller holds m_PositionSpinLock.
//
#pragma code_seg()
VOID
CMiniportWaveRTStream::WriteBytes(
    _In_ ULONG ByteDisplacement
    )
{
    ULONG bufferOffset = (ULONG)(m_ullLinearPosition % m_ulDmaBufferSize);

    while (ByteDisplacement > 0)
    {
        ULONG runWrite = min(ByteDisplacement, m_ulDmaBufferSize - bufferOffset);
        g_FerryxMicRing.ReadInto(m_pDmaBuffer + bufferOffset, runWrite / m_ulBytesPerSample, m_ulBytesPerSample);
        bufferOffset = (bufferOffset + runWrite) % m_ulDmaBufferSize;
        ByteDisplacement -= runWrite;
    }
}

#pragma code_seg()
void
TimerNotifyRT(
    _In_     PEX_TIMER  Timer,
    _In_opt_ PVOID      DeferredContext
    )
{
    UNREFERENCED_PARAMETER(Timer);

    _IRQL_limited_to_(DISPATCH_LEVEL);

    CMiniportWaveRTStream* _this = (CMiniportWaveRTStream*)DeferredContext;
    if (NULL == _this)
    {
        return;
    }

    KIRQL oldIrql;
    KeAcquireSpinLock(&_this->m_PositionSpinLock, &oldIrql);

    LARGE_INTEGER qpc = KeQueryPerformanceCounter(NULL);
    LONGLONG hnsCurrentTime = KSCONVERT_PERFORMANCE_TIME(_this->m_ullPerformanceCounterFrequency.QuadPart, qpc);
    ULONG timeElapsedInMS = (ULONG)((hnsCurrentTime - _this->m_ullLastDPCTimeStamp + _this->m_hnsDPCTimeCarryForward) / 10000);

    if (_this->m_KsState == KSSTATE_RUN && timeElapsedInMS >= _this->m_ulNotificationIntervalMs)
    {
        _this->m_hnsDPCTimeCarryForward = hnsCurrentTime - _this->m_ullLastDPCTimeStamp + _this->m_hnsDPCTimeCarryForward
            - (_this->m_ulNotificationIntervalMs * 10000);
        _this->m_ullLastDPCTimeStamp = hnsCurrentTime;

        _this->UpdatePosition(qpc);

        for (PLIST_ENTRY le = _this->m_NotificationList.Flink; le != &_this->m_NotificationList; le = le->Flink)
        {
            KeSetEvent(CONTAINING_RECORD(le, NotificationListEntry, ListEntry)->NotificationEvent, 0, 0);
        }
    }

    KeReleaseSpinLock(&_this->m_PositionSpinLock, oldIrql);
}
