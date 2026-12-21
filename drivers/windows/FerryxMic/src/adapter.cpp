/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    adapter.cpp

Abstract:

    Driver entry, PnP start and the IOCTL control channel of the FerryxMic
    virtual microphone. Derived from SysVAD adapter.cpp and common.cpp
    (InstallSubdevice, ConnectTopologies), without WDF and without the
    sample's render, offload, Bluetooth and USB endpoints.

    Besides the two PortCls subdevices, the driver registers one device
    interface (GUID_DEVINTERFACE_FERRYXMIC, reference string
    FERRYXMIC_CONTROL_REFERENCE). Create, cleanup, close and device control
    IRPs for that file name are handled here; every other IRP goes to PortCls
    through PcDispatchIrp. Opens are checked against
    D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU).

--*/

#define PUT_GUIDS_HERE
#include <ntifs.h>
#include <initguid.h>
#include "ferryxmic.h"

typedef void (*fnPcDriverUnload)(PDRIVER_OBJECT);
static fnPcDriverUnload gPCDriverUnloadRoutine = NULL;

extern "C" DRIVER_INITIALIZE DriverEntry;
extern "C" DRIVER_UNLOAD DriverUnload;
DRIVER_ADD_DEVICE AddDevice;
_Dispatch_type_(IRP_MJ_PNP) DRIVER_DISPATCH PnpHandler;
_Dispatch_type_(IRP_MJ_CREATE) DRIVER_DISPATCH CreateHandler;
_Dispatch_type_(IRP_MJ_CLEANUP) _Dispatch_type_(IRP_MJ_CLOSE) DRIVER_DISPATCH CloseHandler;
_Dispatch_type_(IRP_MJ_DEVICE_CONTROL) DRIVER_DISPATCH DeviceControlHandler;

//
// File objects opened on the control interface point their FsContext here.
// KS file objects always carry a pool-allocated object header instead.
//
static ULONG g_FerryxMicControlTag;

// Symbolic link of the control interface; one root-enumerated devnode.
static UNICODE_STRING g_ControlSymbolicLink;

// Absolute security descriptor for control-interface opens.
static PSECURITY_DESCRIPTOR g_ControlSecurityDescriptor;

static UNICODE_STRING g_ControlFileName = RTL_CONSTANT_STRING(L"\\" FERRYXMIC_CONTROL_REFERENCE);

#pragma code_seg()
static BOOLEAN
IsControlFileObject(_In_opt_ PFILE_OBJECT FileObject)
{
    return FileObject != NULL && FileObject->FsContext == &g_FerryxMicControlTag;
}

//
// Builds O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU) with the generic
// rights mapped to file rights.
//
#pragma code_seg("INIT")
static NTSTATUS
BuildControlSecurityDescriptor()
{
    PSID systemSid = SeExports->SeLocalSystemSid;
    PSID adminsSid = SeExports->SeAliasAdminsSid;
    PSID interactiveSid = SeExports->SeInteractiveSid;

    ULONG aclSize = sizeof(ACL)
        + 3 * (sizeof(ACCESS_ALLOWED_ACE) - sizeof(ULONG))
        + RtlLengthSid(systemSid)
        + RtlLengthSid(adminsSid)
        + RtlLengthSid(interactiveSid);

    PUCHAR block = (PUCHAR)ExAllocatePool2(
        POOL_FLAG_NON_PAGED, sizeof(SECURITY_DESCRIPTOR) + aclSize, FERRYXMIC_POOLTAG);
    if (NULL == block)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    PSECURITY_DESCRIPTOR sd = (PSECURITY_DESCRIPTOR)block;
    PACL acl = (PACL)(block + sizeof(SECURITY_DESCRIPTOR));
    PGENERIC_MAPPING mapping = IoGetFileObjectGenericMapping();

    ACCESS_MASK fullAccess = GENERIC_ALL;
    RtlMapGenericMask(&fullAccess, mapping);
    ACCESS_MASK readWrite = GENERIC_READ | GENERIC_WRITE;
    RtlMapGenericMask(&readWrite, mapping);

    NTSTATUS status = RtlCreateAcl(acl, aclSize, ACL_REVISION);
    if (NT_SUCCESS(status))
    {
        status = RtlAddAccessAllowedAce(acl, ACL_REVISION, fullAccess, systemSid);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlAddAccessAllowedAce(acl, ACL_REVISION, fullAccess, adminsSid);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlAddAccessAllowedAce(acl, ACL_REVISION, readWrite, interactiveSid);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlCreateSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlSetDaclSecurityDescriptor(sd, TRUE, acl, FALSE);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlSetOwnerSecurityDescriptor(sd, systemSid, FALSE);
    }
    if (NT_SUCCESS(status))
    {
        status = RtlSetGroupSecurityDescriptor(sd, systemSid, FALSE);
    }

    if (!NT_SUCCESS(status))
    {
        ExFreePoolWithTag(block, FERRYXMIC_POOLTAG);
        return status;
    }

    g_ControlSecurityDescriptor = sd;
    return STATUS_SUCCESS;
}

#pragma code_seg("PAGE")
static VOID
DisableControlInterface()
{
    PAGED_CODE();

    if (g_ControlSymbolicLink.Buffer != NULL)
    {
        (void)IoSetDeviceInterfaceState(&g_ControlSymbolicLink, FALSE);
        RtlFreeUnicodeString(&g_ControlSymbolicLink);
        RtlZeroMemory(&g_ControlSymbolicLink, sizeof(g_ControlSymbolicLink));
    }
}

#pragma code_seg("PAGE")
static NTSTATUS
EnableControlInterface(_In_ PDEVICE_OBJECT DeviceObject)
{
    PAGED_CODE();

    if (g_ControlSymbolicLink.Buffer != NULL)
    {
        // A second FerryxMic devnode gets no control interface; the installer
        // never creates one.
        return STATUS_SUCCESS;
    }

    PDEVICE_OBJECT pdo = NULL;
    NTSTATUS status = PcGetPhysicalDeviceObject(DeviceObject, &pdo);
    if (!NT_SUCCESS(status))
    {
        return status;
    }

    UNICODE_STRING reference;
    RtlInitUnicodeString(&reference, FERRYXMIC_CONTROL_REFERENCE);
    status = IoRegisterDeviceInterface(pdo, &GUID_DEVINTERFACE_FERRYXMIC, &reference, &g_ControlSymbolicLink);
    if (!NT_SUCCESS(status))
    {
        RtlZeroMemory(&g_ControlSymbolicLink, sizeof(g_ControlSymbolicLink));
        return status;
    }

    status = IoSetDeviceInterfaceState(&g_ControlSymbolicLink, TRUE);
    if (!NT_SUCCESS(status))
    {
        RtlFreeUnicodeString(&g_ControlSymbolicLink);
        RtlZeroMemory(&g_ControlSymbolicLink, sizeof(g_ControlSymbolicLink));
    }
    return status;
}

typedef NTSTATUS (*PFNCREATEFERRYXMICMINIPORT)(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID ClassId,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_FLAGS PoolFlags);

//
// From CAdapterCommon::InstallSubdevice: create the port, create the
// miniport, bind them and register the subdevice under Name.
//
#pragma code_seg("PAGE")
static NTSTATUS
InstallSubdevice(
    _In_ PDEVICE_OBJECT             DeviceObject,
    _In_ PIRP                       Irp,
    _In_ PRESOURCELIST              ResourceList,
    _In_ PWSTR                      Name,
    _In_ REFGUID                    PortClassId,
    _In_ PFNCREATEFERRYXMICMINIPORT MiniportCreate,
    _Out_ PUNKNOWN*                 OutPortUnknown
    )
{
    PAGED_CODE();

    PPORT port = NULL;
    PUNKNOWN miniport = NULL;
    *OutPortUnknown = NULL;

    NTSTATUS status = PcNewPort(&port, PortClassId);
    if (NT_SUCCESS(status))
    {
        status = MiniportCreate(&miniport, PortClassId, NULL, POOL_FLAG_NON_PAGED);
    }

#pragma warning(push)
    // IPort::Init annotates ResourceList as non-NULL; a root-enumerated device
    // has no resources and PortCls accepts that.
#pragma warning(disable:6387)
    if (NT_SUCCESS(status))
    {
        status = port->Init(DeviceObject, Irp, miniport, NULL, ResourceList);
    }
#pragma warning(pop)

    if (NT_SUCCESS(status))
    {
        status = PcRegisterSubdevice(DeviceObject, Name, port);
    }
    if (NT_SUCCESS(status))
    {
        status = port->QueryInterface(IID_IUnknown, (PVOID*)OutPortUnknown);
    }

    SAFE_RELEASE(miniport);
    SAFE_RELEASE(port);
    return status;
}

#pragma code_seg("PAGE")
NTSTATUS
StartDevice(
    _In_ PDEVICE_OBJECT DeviceObject,
    _In_ PIRP           Irp,
    _In_ PRESOURCELIST  ResourceList
    )
{
    PAGED_CODE();

    PUNKNOWN unknownTopology = NULL;
    PUNKNOWN unknownWave = NULL;

    NTSTATUS status = InstallSubdevice(
        DeviceObject, Irp, ResourceList,
        FERRYXMIC_TOPO_NAME, CLSID_PortTopology, CreateFerryxMicTopoMiniport,
        &unknownTopology);

    if (NT_SUCCESS(status))
    {
        status = InstallSubdevice(
            DeviceObject, Irp, ResourceList,
            FERRYXMIC_WAVE_NAME, CLSID_PortWaveRT, CreateFerryxMicWaveMiniport,
            &unknownWave);
    }

    if (NT_SUCCESS(status))
    {
        // Capture: the topology bridge pin feeds the wave bridge pin.
        status = PcRegisterPhysicalConnection(
            DeviceObject,
            unknownTopology, KSPIN_TOPO_BRIDGE,
            unknownWave, KSPIN_WAVE_BRIDGE);
    }

    if (NT_SUCCESS(status))
    {
        status = EnableControlInterface(DeviceObject);
    }

    SAFE_RELEASE(unknownWave);
    SAFE_RELEASE(unknownTopology);
    return status;
}

#pragma code_seg("PAGE")
NTSTATUS
AddDevice(
    _In_ PDRIVER_OBJECT DriverObject,
    _In_ PDEVICE_OBJECT PhysicalDeviceObject
    )
{
    PAGED_CODE();

    // Two subdevices: wave and topology.
    return PcAddAdapterDevice(DriverObject, PhysicalDeviceObject, PCPFNSTARTDEVICE(StartDevice), 2, 0);
}

#pragma code_seg("PAGE")
NTSTATUS
PnpHandler(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    PAGED_CODE();

    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(Irp);
    switch (stack->MinorFunction)
    {
    case IRP_MN_REMOVE_DEVICE:
    case IRP_MN_SURPRISE_REMOVAL:
    case IRP_MN_STOP_DEVICE:
        DisableControlInterface();
        break;
    default:
        break;
    }

    return PcDispatchIrp(DeviceObject, Irp);
}

#pragma code_seg("PAGE")
NTSTATUS
CreateHandler(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    PAGED_CODE();

    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(Irp);
    PFILE_OBJECT fileObject = stack->FileObject;

    if (fileObject == NULL ||
        fileObject->RelatedFileObject != NULL ||
        !RtlEqualUnicodeString(&fileObject->FileName, &g_ControlFileName, TRUE))
    {
        return PcDispatchIrp(DeviceObject, Irp);
    }

    NTSTATUS status = STATUS_SUCCESS;
    if (Irp->RequestorMode != KernelMode)
    {
        PIO_SECURITY_CONTEXT securityContext = stack->Parameters.Create.SecurityContext;
        PACCESS_STATE accessState = securityContext->AccessState;
        ACCESS_MASK granted = 0;
        PPRIVILEGE_SET privileges = NULL;

        SeLockSubjectContext(&accessState->SubjectSecurityContext);
        BOOLEAN allowed = SeAccessCheck(
            g_ControlSecurityDescriptor,
            &accessState->SubjectSecurityContext,
            TRUE,
            securityContext->DesiredAccess,
            accessState->PreviouslyGrantedAccess,
            &privileges,
            IoGetFileObjectGenericMapping(),
            UserMode,
            &granted,
            &status);
        SeUnlockSubjectContext(&accessState->SubjectSecurityContext);

        if (privileges != NULL)
        {
            SeFreePrivileges(privileges);
        }
        if (!allowed && NT_SUCCESS(status))
        {
            status = STATUS_ACCESS_DENIED;
        }
    }

    if (NT_SUCCESS(status))
    {
        fileObject->FsContext = &g_FerryxMicControlTag;
    }

    Irp->IoStatus.Status = status;
    Irp->IoStatus.Information = 0;
    IoCompleteRequest(Irp, IO_NO_INCREMENT);
    return status;
}

#pragma code_seg("PAGE")
NTSTATUS
CloseHandler(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    PAGED_CODE();

    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(Irp);
    if (!IsControlFileObject(stack->FileObject))
    {
        return PcDispatchIrp(DeviceObject, Irp);
    }

    Irp->IoStatus.Status = STATUS_SUCCESS;
    Irp->IoStatus.Information = 0;
    IoCompleteRequest(Irp, IO_NO_INCREMENT);
    return STATUS_SUCCESS;
}

//
// Non-paged: called 100 times a second on the audio path.
//
#pragma code_seg()
NTSTATUS
DeviceControlHandler(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(Irp);
    if (!IsControlFileObject(stack->FileObject))
    {
        return PcDispatchIrp(DeviceObject, Irp);
    }

    NTSTATUS status;
    ULONG_PTR information = 0;
    PVOID buffer = Irp->AssociatedIrp.SystemBuffer;

    switch (stack->Parameters.DeviceIoControl.IoControlCode)
    {
    case IOCTL_FERRYXMIC_WRITE:
        if (stack->Parameters.DeviceIoControl.InputBufferLength != FERRYXMIC_FRAME_BYTES || buffer == NULL)
        {
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        g_FerryxMicRing.WriteFrame((const ULONG*)buffer);
        status = STATUS_SUCCESS;
        break;

    case IOCTL_FERRYXMIC_VERSION:
        if (stack->Parameters.DeviceIoControl.OutputBufferLength < sizeof(ULONG) || buffer == NULL)
        {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        *(PULONG)buffer = FERRYXMIC_DRIVER_VERSION;
        information = sizeof(ULONG);
        status = STATUS_SUCCESS;
        break;

    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }

    Irp->IoStatus.Status = status;
    Irp->IoStatus.Information = information;
    IoCompleteRequest(Irp, IO_NO_INCREMENT);
    return status;
}

#pragma code_seg("PAGE")
void
DriverUnload(
    _In_ PDRIVER_OBJECT DriverObject
    )
{
    PAGED_CODE();

    if (gPCDriverUnloadRoutine != NULL)
    {
        gPCDriverUnloadRoutine(DriverObject);
    }
    if (g_ControlSecurityDescriptor != NULL)
    {
        ExFreePoolWithTag(g_ControlSecurityDescriptor, FERRYXMIC_POOLTAG);
        g_ControlSecurityDescriptor = NULL;
    }
}

#pragma code_seg("INIT")
extern "C" NTSTATUS
DriverEntry(
    _In_ PDRIVER_OBJECT     DriverObject,
    _In_ PUNICODE_STRING    RegistryPathName
    )
{
    g_FerryxMicRing.Init();
    RtlZeroMemory(&g_ControlSymbolicLink, sizeof(g_ControlSymbolicLink));

    NTSTATUS status = BuildControlSecurityDescriptor();
    if (!NT_SUCCESS(status))
    {
        return status;
    }

    status = PcInitializeAdapterDriver(DriverObject, RegistryPathName, (PDRIVER_ADD_DEVICE)AddDevice);
    if (!NT_SUCCESS(status))
    {
        ExFreePoolWithTag(g_ControlSecurityDescriptor, FERRYXMIC_POOLTAG);
        g_ControlSecurityDescriptor = NULL;
        return status;
    }

    DriverObject->MajorFunction[IRP_MJ_PNP] = PnpHandler;
    DriverObject->MajorFunction[IRP_MJ_CREATE] = CreateHandler;
    DriverObject->MajorFunction[IRP_MJ_CLEANUP] = CloseHandler;
    DriverObject->MajorFunction[IRP_MJ_CLOSE] = CloseHandler;
    DriverObject->MajorFunction[IRP_MJ_DEVICE_CONTROL] = DeviceControlHandler;

    gPCDriverUnloadRoutine = DriverObject->DriverUnload;
    DriverObject->DriverUnload = DriverUnload;

    return STATUS_SUCCESS;
}
#pragma code_seg()
