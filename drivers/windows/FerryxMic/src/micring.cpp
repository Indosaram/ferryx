/*++

Copyright (c) Ferryx contributors. All rights reserved.
Licensed under the Microsoft Public License (MS-PL); see LICENSE-MS-PL.txt.

Module Name:

    micring.cpp

Abstract:

    200 ms sample ring between IOCTL_FERRYXMIC_WRITE and the WaveRT capture
    copy. Samples are kept as sanitized IEEE-754 single bit patterns and
    converted with integer arithmetic only.

--*/

#include "ferryxmic.h"

CFerryxMicRing g_FerryxMicRing;

#define F32_SIGN        0x80000000UL
#define F32_ABS_MASK    0x7FFFFFFFUL
#define F32_EXP_MASK    0x7F800000UL
#define F32_ONE         0x3F800000UL

#pragma code_seg()

VOID CFerryxMicRing::Init()
{
    KeInitializeSpinLock(&m_Lock);
    m_Read = 0;
    m_Count = 0;
    RtlZeroMemory(m_Samples, sizeof(m_Samples));
}

VOID CFerryxMicRing::Reset()
{
    KIRQL oldIrql;
    KeAcquireSpinLock(&m_Lock, &oldIrql);
    m_Read = 0;
    m_Count = 0;
    KeReleaseSpinLock(&m_Lock, oldIrql);
}

// NaN and +/-Inf become silence, |x| > 1 is clamped to +/-1, denormals to 0.
ULONG CFerryxMicRing::SanitizeSampleBits(_In_ ULONG Bits)
{
    ULONG magnitude = Bits & F32_ABS_MASK;
    if ((magnitude & F32_EXP_MASK) == F32_EXP_MASK)
    {
        return 0;
    }
    if ((magnitude & F32_EXP_MASK) == 0)
    {
        return 0;
    }
    if (magnitude > F32_ONE)
    {
        return (Bits & F32_SIGN) | F32_ONE;
    }
    return Bits;
}

// Bits must already be sanitized (|x| <= 1). Rounds x * 32768 to nearest and
// saturates to the int16 range.
SHORT CFerryxMicRing::SampleBitsToPcm16(_In_ ULONG Bits)
{
    ULONG exponent = (Bits & F32_EXP_MASK) >> 23;
    if (exponent == 0)
    {
        return 0;
    }
    ULONG mantissa = (Bits & 0x007FFFFFUL) | 0x00800000UL;
    // value * 32768 = mantissa * 2^(exponent - 127 - 23 + 15) = mantissa >> (135 - exponent)
    LONG magnitude;
    if (exponent >= 135)
    {
        magnitude = 32768;
    }
    else
    {
        ULONG shift = 135 - exponent;
        if (shift >= 25)
        {
            return 0;
        }
        magnitude = (LONG)((mantissa + (1UL << (shift - 1))) >> shift);
    }
    if (Bits & F32_SIGN)
    {
        return (SHORT)(-(magnitude > 32768 ? 32768 : magnitude));
    }
    return (SHORT)(magnitude > 32767 ? 32767 : magnitude);
}

VOID CFerryxMicRing::WriteFrame(_In_reads_(FERRYXMIC_FRAME_SAMPLES) const ULONG* SampleBits)
{
    KIRQL oldIrql;
    KeAcquireSpinLock(&m_Lock, &oldIrql);

    if (m_Count + FERRYXMIC_FRAME_SAMPLES > FERRYXMIC_RING_SAMPLES)
    {
        // Keep latency bounded: drop the oldest samples instead of the new frame.
        ULONG drop = m_Count + FERRYXMIC_FRAME_SAMPLES - FERRYXMIC_RING_SAMPLES;
        m_Read = (m_Read + drop) % FERRYXMIC_RING_SAMPLES;
        m_Count -= drop;
    }

    ULONG write = (m_Read + m_Count) % FERRYXMIC_RING_SAMPLES;
    for (ULONG i = 0; i < FERRYXMIC_FRAME_SAMPLES; i++)
    {
        m_Samples[write] = SanitizeSampleBits(SampleBits[i]);
        write = (write + 1) % FERRYXMIC_RING_SAMPLES;
    }
    m_Count += FERRYXMIC_FRAME_SAMPLES;

    KeReleaseSpinLock(&m_Lock, oldIrql);
}

VOID CFerryxMicRing::ReadInto(
    _Out_writes_bytes_(Count * BytesPerSample) BYTE* Dest,
    _In_ ULONG Count,
    _In_ ULONG BytesPerSample)
{
    KIRQL oldIrql;
    KeAcquireSpinLock(&m_Lock, &oldIrql);

    for (ULONG i = 0; i < Count; i++)
    {
        ULONG bits = 0;
        if (m_Count > 0)
        {
            bits = m_Samples[m_Read];
            m_Read = (m_Read + 1) % FERRYXMIC_RING_SAMPLES;
            m_Count--;
        }

        if (BytesPerSample == 4)
        {
            RtlCopyMemory(Dest + (SIZE_T)i * 4, &bits, sizeof(bits));
        }
        else
        {
            SHORT pcm = SampleBitsToPcm16(bits);
            RtlCopyMemory(Dest + (SIZE_T)i * 2, &pcm, sizeof(pcm));
        }
    }

    KeReleaseSpinLock(&m_Lock, oldIrql);
}
