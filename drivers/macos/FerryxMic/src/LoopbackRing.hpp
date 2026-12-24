#pragma once

#include <array>
#include <atomic>
#include <cstdint>
#include <limits>

namespace ferryxmic {

// Ring indexed by absolute sample time on the clock both devices share.
// One writer (the hidden device's mixed output) and any number of readers (clients
// of the public input device). A reader sees a sample only while it lies inside the
// last `Frames` samples the writer produced, so a stopped or restarted writer reads
// as silence instead of replaying stale audio.
template <uint32_t Frames>
class LoopbackRing
{
public:
    LoopbackRing()
    {
        for (auto& s : samples_) {
            s.store(0.0f, std::memory_order_relaxed);
        }
    }

    void Write(int64_t sampleTime, const float* src, uint32_t count)
    {
        const int64_t end = writeEnd_.load(std::memory_order_relaxed);
        if (end != NoData && sampleTime > end) {
            const int64_t gap = sampleTime - end;
            const int64_t clear = gap < int64_t(Frames) ? gap : int64_t(Frames);
            for (int64_t t = sampleTime - clear; t < sampleTime; t++) {
                samples_[Slot(t)].store(0.0f, std::memory_order_relaxed);
            }
        }
        for (uint32_t i = 0; i < count; i++) {
            samples_[Slot(sampleTime + i)].store(src[i], std::memory_order_relaxed);
        }
        const int64_t newEnd = sampleTime + int64_t(count);
        if (end == NoData || newEnd > end) {
            writeEnd_.store(newEnd, std::memory_order_release);
        }
    }

    void Read(int64_t sampleTime, float* dst, uint32_t count) const
    {
        const int64_t end = writeEnd_.load(std::memory_order_acquire);
        for (uint32_t i = 0; i < count; i++) {
            const int64_t t = sampleTime + i;
            const bool valid = end != NoData && t < end && t >= end - int64_t(Frames);
            dst[i] = valid ? samples_[Slot(t)].load(std::memory_order_relaxed) : 0.0f;
        }
    }

private:
    static constexpr int64_t NoData = std::numeric_limits<int64_t>::min();

    static size_t Slot(int64_t t)
    {
        const int64_t m = t % int64_t(Frames);
        return size_t(m < 0 ? m + int64_t(Frames) : m);
    }

    std::array<std::atomic<float>, Frames> samples_;
    std::atomic<int64_t> writeEnd_{NoData};

    static_assert(std::atomic<float>::is_always_lock_free, "realtime path must not lock");
    static_assert(std::atomic<int64_t>::is_always_lock_free, "realtime path must not lock");
};

} // namespace ferryxmic
