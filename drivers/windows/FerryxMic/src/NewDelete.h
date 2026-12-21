/*++

Copyright (c) Microsoft Corporation All Rights Reserved
Portions Copyright (c) Ferryx contributors.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    NewDelete.h

Abstract:

    Placement new and delete operators, from SysVAD EndpointsCommon/NewDelete.h.
    Every allocation goes through ExAllocatePool2, which never returns
    executable non-paged pool (HVCI). The plain operator delete(void*)
    comes from stdunk.lib, which portcls drivers must link.

--*/

#pragma once

PVOID operator new(size_t iSize, POOL_FLAGS poolFlags, ULONG tag);
PVOID operator new(size_t iSize, POOL_FLAGS poolFlags);
void __cdecl operator delete(PVOID pVoid, ULONG tag);
void __cdecl operator delete(_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid, _In_ size_t cbSize);
void __cdecl operator delete[](_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid, _In_ size_t cbSize);
void __cdecl operator delete[](_Pre_maybenull_ __drv_freesMem(Mem) PVOID pVoid);
