/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    mintopo.cpp

Abstract:

    Topology miniport for the FerryxMic capture endpoint. Derived from SysVAD
    EndpointsCommon/mintopo.cpp and TabletAudioSample/micintoptable.h. The
    filter only connects the microphone pin to the wave bridge pin; there are
    no volume, mute or jack nodes, so Windows applies its software volume.

--*/

#include "ferryxmic.h"

static KSDATARANGE FerryxMicTopoBridgeRanges[] =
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

static PKSDATARANGE FerryxMicTopoBridgeRangePointers[] =
{
    &FerryxMicTopoBridgeRanges[0]
};

static PCPIN_DESCRIPTOR FerryxMicTopoPins[] =
{
    // KSPIN_TOPO_MIC_ELEMENTS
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
            SIZEOF_ARRAY(FerryxMicTopoBridgeRangePointers),
            FerryxMicTopoBridgeRangePointers,
            KSPIN_DATAFLOW_IN,
            KSPIN_COMMUNICATION_NONE,
            &KSNODETYPE_MICROPHONE,
            &FERRYXMIC_PIN_NAME,
            0
        }
    },
    // KSPIN_TOPO_BRIDGE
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
            SIZEOF_ARRAY(FerryxMicTopoBridgeRangePointers),
            FerryxMicTopoBridgeRangePointers,
            KSPIN_DATAFLOW_OUT,
            KSPIN_COMMUNICATION_NONE,
            &KSCATEGORY_AUDIO,
            NULL,
            0
        }
    }
};

static PCCONNECTION_DESCRIPTOR FerryxMicTopoConnections[] =
{
    { PCFILTER_NODE, KSPIN_TOPO_MIC_ELEMENTS, PCFILTER_NODE, KSPIN_TOPO_BRIDGE }
};

static PCFILTER_DESCRIPTOR FerryxMicTopoFilterDescriptor =
{
    0,                                          // Version
    NULL,                                       // AutomationTable
    sizeof(PCPIN_DESCRIPTOR),                   // PinSize
    SIZEOF_ARRAY(FerryxMicTopoPins),            // PinCount
    FerryxMicTopoPins,                          // Pins
    sizeof(PCNODE_DESCRIPTOR),                  // NodeSize
    0,                                          // NodeCount
    NULL,                                       // Nodes
    SIZEOF_ARRAY(FerryxMicTopoConnections),     // ConnectionCount
    FerryxMicTopoConnections,                   // Connections
    0,                                          // CategoryCount
    NULL                                        // Categories
};

class CMiniportTopology :
    public IMiniportTopology,
    public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    DEFINE_STD_CONSTRUCTOR(CMiniportTopology);
    ~CMiniportTopology();

    IMP_IMiniportTopology;
};

#pragma code_seg("PAGE")
NTSTATUS
CreateFerryxMicTopoMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_FLAGS PoolFlags
    )
{
    PAGED_CODE();

    CMiniportTopology* obj = new (PoolFlags, FERRYXMIC_POOLTAG) CMiniportTopology(UnknownOuter);
    if (NULL == obj)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    obj->AddRef();
    *Unknown = reinterpret_cast<IUnknown*>(static_cast<IMiniportTopology*>(obj));
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
CMiniportTopology::~CMiniportTopology()
{
    PAGED_CODE();
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportTopology::NonDelegatingQueryInterface(
    _In_ REFIID Interface,
    _COM_Outptr_ PVOID* Object
    )
{
    PAGED_CODE();

    if (IsEqualGUIDAligned(Interface, IID_IUnknown))
    {
        *Object = PVOID(PUNKNOWN(PMINIPORTTOPOLOGY(this)));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniport))
    {
        *Object = PVOID(PMINIPORT(this));
    }
    else if (IsEqualGUIDAligned(Interface, IID_IMiniportTopology))
    {
        *Object = PVOID(PMINIPORTTOPOLOGY(this));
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
CMiniportTopology::Init(
    _In_ PUNKNOWN       UnknownAdapter,
    _In_ PRESOURCELIST  ResourceList,
    _In_ PPORTTOPOLOGY  Port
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
CMiniportTopology::GetDescription(
    _Out_ PPCFILTER_DESCRIPTOR* OutFilterDescriptor
    )
{
    PAGED_CODE();

    *OutFilterDescriptor = &FerryxMicTopoFilterDescriptor;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
STDMETHODIMP_(NTSTATUS)
CMiniportTopology::DataRangeIntersection(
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
    return STATUS_NOT_IMPLEMENTED;
}
