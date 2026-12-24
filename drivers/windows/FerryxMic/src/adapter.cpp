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

    Besides the PortCls adapter FDO, the driver creates one non-PnP control
    device object, \Device\FerryxMicControl (Win32 \\.\FerryxMicControl),
    (FILE_DEVICE_SECURE_OPEN). Opens are checked in IRP_MJ_CREATE against
    D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU), built with ExAllocatePool2
    (wdmsec.lib is not linked: its IoCreateDeviceSecure pulls in
    ExAllocatePoolWithTag).

    IRP routing: PortCls installs its own handlers for every IRP_MJ_* (and
    KS fast I/O) on the driver object, and those handlers treat each file
    object's FsContext as a KS object header. The control device's file
    objects have no such header, so they must never reach PortCls or KS.
    DriverEntry therefore saves PortCls's table and installs DispatchRouter
    for every major function: IRPs for the control device go to
    ControlDispatch, which serves CREATE, CLEANUP, CLOSE and DEVICE_CONTROL
    and fails everything else with STATUS_INVALID_DEVICE_REQUEST; IRPs for
    the audio FDO go unchanged to the handler PortCls installed for that major
    function (PnP is observed on the way to tear the control device down).
    The driver's fast I/O table is replaced by one whose read, write and
    device-control entries decline (return FALSE, forcing the IRP path) for
    the control device and forward to KS for audio devices; every other fast
    I/O entry is left NULL, which also just selects the IRP path.

    Routing tests DeviceObject->DeviceType, which never changes: the control
    device is FERRYXMIC_DEVICE_TYPE (FILE_DEVICE_UNKNOWN), PortCls FDOs are
    FILE_DEVICE_KS. It must not test "== the current control device": a
    handle opened before a stop/remove keeps its old, delete-pending device
    object, and its IRPs, fast I/O, cleanup and close must still land here.

    Control device lifetime: created at the end of StartDevice, deleted on
    STOP, SURPRISE_REMOVAL and REMOVE of the audio devnode (a reinstall
    restarts the devnode, so it gets a fresh control device). Deletion first
    waits out every IOCTL in flight (EX_RUNDOWN_REF in the device extension),
    so after that no IOCTL touches the ring through this device; later IOCTLs
    on handles that are still open fail with STATUS_DEVICE_REMOVED. The I/O
    manager keeps a delete-pending device object, and with it the extension
    and this driver image, until the last handle closes, so cleanup and close
    on such handles are safe. The control device never references adapter
    state; the ring is a driver global initialized once in DriverEntry and
    only Reset() (under its lock) afterwards.

    Only one FerryxMic devnode is supported: AddDevice refuses a second one.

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

static DECLARE_CONST_UNICODE_STRING(g_ControlDeviceName, FERRYXMIC_CONTROL_DEVICE_NAME);
static DECLARE_CONST_UNICODE_STRING(g_ControlLinkName, FERRYXMIC_CONTROL_LINK_NAME);

// Absolute security descriptor for control-device opens.
static PSECURITY_DESCRIPTOR g_ControlSecurityDescriptor;

// Lives as long as the control device object, i.e. past IoDeleteDevice
// until the last handle on it closes.
typedef struct _FERRYXMIC_CONTROL_EXTENSION
{
    // IOCTLs hold this while they touch the ring; deletion runs it down.
    EX_RUNDOWN_REF Rundown;
} FERRYXMIC_CONTROL_EXTENSION, *PFERRYXMIC_CONTROL_EXTENSION;

// The current control device; NULL while no FerryxMic devnode is started.
// Only creation and deletion use it, never IRP routing (see the top note).
static PDEVICE_OBJECT g_ControlDevice;

// PDO of the one FerryxMic devnode this driver serves.
static PVOID g_AdapterPdo;

// PortCls's dispatch and fast I/O tables, saved before DispatchRouter and
// g_FastIoRouter replace them.
static PDRIVER_DISPATCH g_PortClsDispatch[IRP_MJ_MAXIMUM_FUNCTION + 1];
static PFAST_IO_DISPATCH g_PortClsFastIo;
static FAST_IO_DISPATCH g_FastIoRouter;

#pragma code_seg()
static BOOLEAN
IsControlDevice(_In_ PDEVICE_OBJECT DeviceObject)
{
    return DeviceObject->DeviceType == FERRYXMIC_DEVICE_TYPE;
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
DeleteControlDevice()
{
    PAGED_CODE();

    PDEVICE_OBJECT device = g_ControlDevice;
    if (device == NULL)
    {
        return;
    }
    g_ControlDevice = NULL;

    (void)IoDeleteSymbolicLink((PUNICODE_STRING)&g_ControlLinkName);
    // Waits for IOCTLs in flight; new ones fail with STATUS_DEVICE_REMOVED.
    ExWaitForRundownProtectionRelease(
        &((PFERRYXMIC_CONTROL_EXTENSION)device->DeviceExtension)->Rundown);
    // Removes the name now; the object stays until its last handle closes.
    IoDeleteDevice(device);
}

#pragma code_seg("PAGE")
static NTSTATUS
CreateControlDevice(_In_ PDRIVER_OBJECT DriverObject)
{
    PAGED_CODE();

    if (g_ControlDevice != NULL)
    {
        return STATUS_SUCCESS;
    }

    PDEVICE_OBJECT device = NULL;
    NTSTATUS status = IoCreateDevice(
        DriverObject, sizeof(FERRYXMIC_CONTROL_EXTENSION), (PUNICODE_STRING)&g_ControlDeviceName,
        FERRYXMIC_DEVICE_TYPE, FILE_DEVICE_SECURE_OPEN, FALSE, &device);
    if (!NT_SUCCESS(status))
    {
        return status;
    }
    ExInitializeRundownProtection(&((PFERRYXMIC_CONTROL_EXTENSION)device->DeviceExtension)->Rundown);

    status = IoCreateSymbolicLink((PUNICODE_STRING)&g_ControlLinkName, (PUNICODE_STRING)&g_ControlDeviceName);
    if (!NT_SUCCESS(status))
    {
        IoDeleteDevice(device);
        return status;
    }

    device->Flags |= DO_BUFFERED_IO;
    device->Flags &= ~DO_DEVICE_INITIALIZING;
    g_ControlDevice = device;
    return STATUS_SUCCESS;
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
        status = CreateControlDevice(DeviceObject->DriverObject);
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

    // One devnode only: the control device and the capture ring are global.
    PVOID previous = InterlockedCompareExchangePointer(&g_AdapterPdo, PhysicalDeviceObject, NULL);
    if (previous != NULL && previous != PhysicalDeviceObject)
    {
        return STATUS_DEVICE_BUSY;
    }

    // Two subdevices: wave and topology.
    NTSTATUS status = PcAddAdapterDevice(DriverObject, PhysicalDeviceObject, PCPFNSTARTDEVICE(StartDevice), 2, 0);
    if (!NT_SUCCESS(status))
    {
        (void)InterlockedCompareExchangePointer(&g_AdapterPdo, NULL, PhysicalDeviceObject);
    }
    return status;
}

//
// Audio FDO PnP: tear the control device down before PortCls removes the
// adapter, then hand the IRP to PortCls.
//
#pragma code_seg("PAGE")
static NTSTATUS
PnpHandler(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    PAGED_CODE();

    switch (IoGetCurrentIrpStackLocation(Irp)->MinorFunction)
    {
    case IRP_MN_REMOVE_DEVICE:
        DeleteControlDevice();
        // Reset, never re-Init: KeInitializeSpinLock under a holder is a bug.
        g_FerryxMicRing.Reset();
        g_AdapterPdo = NULL;
        break;
    case IRP_MN_SURPRISE_REMOVAL:
    case IRP_MN_STOP_DEVICE:
        DeleteControlDevice();
        break;
    default:
        break;
    }

    return g_PortClsDispatch[IRP_MJ_PNP](DeviceObject, Irp);
}

//
// Control device IRPs. Non-paged: DEVICE_CONTROL runs 100 times a second.
//
#pragma code_seg()
static NTSTATUS
ControlDispatch(_In_ PDEVICE_OBJECT DeviceObject, _Inout_ PIRP Irp)
{
    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(Irp);
    PFERRYXMIC_CONTROL_EXTENSION extension = (PFERRYXMIC_CONTROL_EXTENSION)DeviceObject->DeviceExtension;
    NTSTATUS status = STATUS_SUCCESS;
    ULONG_PTR information = 0;
    PVOID buffer = Irp->AssociatedIrp.SystemBuffer;

    switch (stack->MajorFunction)
    {
    case IRP_MJ_CREATE:
        // Only the device itself; no namespace below it.
        if (stack->FileObject != NULL && stack->FileObject->FileName.Length != 0)
        {
            status = STATUS_OBJECT_NAME_NOT_FOUND;
        }
        else if (Irp->RequestorMode != KernelMode)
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
        break;

    case IRP_MJ_CLEANUP:
    case IRP_MJ_CLOSE:
        break;

    case IRP_MJ_DEVICE_CONTROL:
        // Fails once DeleteControlDevice ran: the handle outlived its devnode.
        if (!ExAcquireRundownProtection(&extension->Rundown))
        {
            status = STATUS_DEVICE_REMOVED;
            break;
        }
        switch (stack->Parameters.DeviceIoControl.IoControlCode)
        {
        case IOCTL_FERRYXMIC_WRITE:
            if (stack->Parameters.DeviceIoControl.InputBufferLength != FERRYXMIC_FRAME_BYTES || buffer == NULL)
            {
                status = STATUS_INVALID_BUFFER_SIZE;
                break;
            }
            g_FerryxMicRing.WriteFrame((const ULONG*)buffer);
            break;

        case IOCTL_FERRYXMIC_VERSION:
            if (stack->Parameters.DeviceIoControl.OutputBufferLength < sizeof(ULONG) || buffer == NULL)
            {
                status = STATUS_BUFFER_TOO_SMALL;
                break;
            }
            *(PULONG)buffer = FERRYXMIC_DRIVER_VERSION;
            information = sizeof(ULONG);
            break;

        default:
            status = STATUS_INVALID_DEVICE_REQUEST;
            break;
        }
        ExReleaseRundownProtection(&extension->Rundown);
        break;

    case IRP_MJ_PNP:
        // Not a PnP device: leave the I/O manager's STATUS_NOT_SUPPORTED.
        status = Irp->IoStatus.Status;
        information = Irp->IoStatus.Information;
        break;

    default:
        // Read, write, flush, query/set security, query/set information and
        // the rest: the control device supports none of them.
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }

    Irp->IoStatus.Status = status;
    Irp->IoStatus.Information = information;
    IoCompleteRequest(Irp, IO_NO_INCREMENT);
    return status;
}

//
// Installed for every IRP_MJ_*; see the routing note at the top of the file.
//
#pragma code_seg()
static NTSTATUS
DispatchRouter(
    _In_    PDEVICE_OBJECT  DeviceObject,
    _Inout_ PIRP            Irp
    )
{
    if (IsControlDevice(DeviceObject))
    {
        return ControlDispatch(DeviceObject, Irp);
    }

    UCHAR major = IoGetCurrentIrpStackLocation(Irp)->MajorFunction;
    if (major == IRP_MJ_PNP)
    {
        return PnpHandler(DeviceObject, Irp);
    }
    return g_PortClsDispatch[major](DeviceObject, Irp);
}

#pragma code_seg()
static BOOLEAN
FastIoRead(
    _In_ PFILE_OBJECT FileObject, _In_ PLARGE_INTEGER FileOffset, _In_ ULONG Length, _In_ BOOLEAN Wait,
    _In_ ULONG LockKey, _Out_ PVOID Buffer, _Out_ PIO_STATUS_BLOCK IoStatus, _In_ PDEVICE_OBJECT DeviceObject)
{
    if (IsControlDevice(DeviceObject) || g_PortClsFastIo == NULL || g_PortClsFastIo->FastIoRead == NULL)
    {
        return FALSE;
    }
    return g_PortClsFastIo->FastIoRead(FileObject, FileOffset, Length, Wait, LockKey, Buffer, IoStatus, DeviceObject);
}

#pragma code_seg()
static BOOLEAN
FastIoWrite(
    _In_ PFILE_OBJECT FileObject, _In_ PLARGE_INTEGER FileOffset, _In_ ULONG Length, _In_ BOOLEAN Wait,
    _In_ ULONG LockKey, _In_ PVOID Buffer, _Out_ PIO_STATUS_BLOCK IoStatus, _In_ PDEVICE_OBJECT DeviceObject)
{
    if (IsControlDevice(DeviceObject) || g_PortClsFastIo == NULL || g_PortClsFastIo->FastIoWrite == NULL)
    {
        return FALSE;
    }
    return g_PortClsFastIo->FastIoWrite(FileObject, FileOffset, Length, Wait, LockKey, Buffer, IoStatus, DeviceObject);
}

#pragma code_seg()
static BOOLEAN
FastIoDeviceControl(
    _In_ PFILE_OBJECT FileObject, _In_ BOOLEAN Wait, _In_opt_ PVOID InputBuffer, _In_ ULONG InputBufferLength,
    _Out_opt_ PVOID OutputBuffer, _In_ ULONG OutputBufferLength, _In_ ULONG IoControlCode,
    _Out_ PIO_STATUS_BLOCK IoStatus, _In_ PDEVICE_OBJECT DeviceObject)
{
    if (IsControlDevice(DeviceObject) || g_PortClsFastIo == NULL || g_PortClsFastIo->FastIoDeviceControl == NULL)
    {
        return FALSE;
    }
    return g_PortClsFastIo->FastIoDeviceControl(
        FileObject, Wait, InputBuffer, InputBufferLength, OutputBuffer, OutputBufferLength,
        IoControlCode, IoStatus, DeviceObject);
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
    DeleteControlDevice();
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
    // The only Init of the ring and its spinlock.
    g_FerryxMicRing.Init();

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

    for (ULONG major = 0; major <= IRP_MJ_MAXIMUM_FUNCTION; major++)
    {
        g_PortClsDispatch[major] = DriverObject->MajorFunction[major];
        DriverObject->MajorFunction[major] = DispatchRouter;
    }

    g_PortClsFastIo = DriverObject->FastIoDispatch;
    RtlZeroMemory(&g_FastIoRouter, sizeof(g_FastIoRouter));
    g_FastIoRouter.SizeOfFastIoDispatch = sizeof(g_FastIoRouter);
    g_FastIoRouter.FastIoRead = FastIoRead;
    g_FastIoRouter.FastIoWrite = FastIoWrite;
    g_FastIoRouter.FastIoDeviceControl = FastIoDeviceControl;
    DriverObject->FastIoDispatch = &g_FastIoRouter;

    gPCDriverUnloadRoutine = DriverObject->DriverUnload;
    DriverObject->DriverUnload = DriverUnload;

    return STATUS_SUCCESS;
}
#pragma code_seg()
