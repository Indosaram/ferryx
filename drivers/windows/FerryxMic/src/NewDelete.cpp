/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    NewDelete.cpp

Abstract:

    Placement new and delete operators, from SysVAD EndpointsCommon/NewDelete.cpp.

--*/

#include "ferryxmic.h"

#pragma code_seg()

PVOID operator new(size_t iSize, POOL_FLAGS poolFlags, ULONG tag)
{
    PVOID result = ExAllocatePool2(poolFlags, iSize, tag);
    return result;
}

PVOID operator new(size_t iSize, POOL_FLAGS poolFlags)
{
    PVOID result = ExAllocatePool2(poolFlags, iSize, FERRYXMIC_POOLTAG);
    return result;
}

void __cdecl operator delete(PVOID pVoid, ULONG tag)
{
    if (pVoid)
    {
        ExFreePoolWithTag(pVoid, tag);
    }
}

void __cdecl operator delete(_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid, _In_ size_t cbSize)
{
    UNREFERENCED_PARAMETER(cbSize);
    if (pVoid)
    {
        ExFreePoolWithTag(pVoid, FERRYXMIC_POOLTAG);
    }
}

void __cdecl operator delete(PVOID pVoid)
{
    if (pVoid)
    {
        ExFreePoolWithTag(pVoid, FERRYXMIC_POOLTAG);
    }
}

void __cdecl operator delete[](_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid, _In_ size_t cbSize)
{
    UNREFERENCED_PARAMETER(cbSize);
    if (pVoid)
    {
        ExFreePoolWithTag(pVoid, FERRYXMIC_POOLTAG);
    }
}

void __cdecl operator delete[](_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid)
{
    if (pVoid)
    {
        ExFreePoolWithTag(pVoid, FERRYXMIC_POOLTAG);
    }
}
