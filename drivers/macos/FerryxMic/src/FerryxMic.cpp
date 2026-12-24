#include "FerryxMicConfig.hpp"
#include "LoopbackRing.hpp"

#include <aspl/Driver.hpp>

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>

#include <memory>

namespace {

using Ring = ferryxmic::LoopbackRing<ferryxmic::RingFrames>;

// Both devices report zero timestamps from one anchor so a sample time means the same
// instant on the writer and on the microphone; the ring is indexed by that time.
class SharedClock
{
public:
    SharedClock()
        : anchor_(mach_absolute_time())
    {
        mach_timebase_info_data_t tb;
        mach_timebase_info(&tb);
        const double ticksPerSecond = 1e9 * double(tb.denom) / double(tb.numer);
        ticksPerPeriod_ = ticksPerSecond / ferryxmic::SampleRate * ferryxmic::RingFrames;
    }

    void ZeroTimeStamp(Float64* sampleTime, UInt64* hostTime) const
    {
        const UInt64 period = UInt64(double(mach_absolute_time() - anchor_) / ticksPerPeriod_);
        *sampleTime = Float64(period) * ferryxmic::RingFrames;
        *hostTime = anchor_ + UInt64(double(period) * ticksPerPeriod_);
    }

private:
    UInt64 anchor_;
    double ticksPerPeriod_;
};

class FerryxDevice : public aspl::Device
{
public:
    FerryxDevice(std::shared_ptr<const aspl::Context> context,
        const aspl::DeviceParameters& params,
        std::shared_ptr<const SharedClock> clock,
        bool hidden)
        : aspl::Device(std::move(context), params)
        , clock_(std::move(clock))
        , hidden_(hidden)
    {
        RegisterCustomProperty(ferryxmic::VersionProperty, []() -> CFPropertyListRef {
            const SInt32 version = SInt32(ferryxmic::DriverVersion);
            return CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &version);
        });
    }

    bool GetIsHidden() const override
    {
        return hidden_;
    }

protected:
    OSStatus GetZeroTimeStampImpl(UInt32, Float64* outSampleTime, UInt64* outHostTime, UInt64* outSeed) override
    {
        clock_->ZeroTimeStamp(outSampleTime, outHostTime);
        *outSeed = 1;
        return kAudioHardwareNoError;
    }

private:
    std::shared_ptr<const SharedClock> clock_;
    bool hidden_;
};

class WriterHandler : public aspl::IORequestHandler
{
public:
    explicit WriterHandler(std::shared_ptr<Ring> ring)
        : ring_(std::move(ring))
    {
    }

    void OnWriteMixedOutput(const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        const void* bytes,
        UInt32 bytesCount) override
    {
        ring_->Write(int64_t(timestamp), static_cast<const float*>(bytes), bytesCount / sizeof(float));
    }

private:
    std::shared_ptr<Ring> ring_;
};

class MicHandler : public aspl::IORequestHandler
{
public:
    explicit MicHandler(std::shared_ptr<Ring> ring)
        : ring_(std::move(ring))
    {
    }

    void OnReadClientInput(const std::shared_ptr<aspl::Client>&,
        const std::shared_ptr<aspl::Stream>&,
        Float64,
        Float64 timestamp,
        void* bytes,
        UInt32 bytesCount) override
    {
        ring_->Read(int64_t(timestamp), static_cast<float*>(bytes), bytesCount / sizeof(float));
    }

private:
    std::shared_ptr<Ring> ring_;
};

aspl::StreamParameters MonoFloatStream(aspl::Direction direction)
{
    aspl::StreamParameters p;
    p.Direction = direction;
    p.Format.mSampleRate = ferryxmic::SampleRate;
    p.Format.mFormatID = kAudioFormatLinearPCM;
    p.Format.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    p.Format.mBitsPerChannel = 32;
    p.Format.mChannelsPerFrame = 1;
    p.Format.mBytesPerFrame = sizeof(float);
    p.Format.mFramesPerPacket = 1;
    p.Format.mBytesPerPacket = sizeof(float);
    return p;
}

aspl::DeviceParameters CommonDeviceParameters()
{
    aspl::DeviceParameters p;
    p.Manufacturer = "Ferryx";
    p.ModelUID = ferryxmic::ModelUID;
    p.SampleRate = ferryxmic::SampleRate;
    p.ChannelCount = 1;
    p.ZeroTimeStampPeriod = ferryxmic::RingFrames;
    p.ClockDomain = 'FXMC';
    p.FirmwareVersion = std::to_string(ferryxmic::DriverVersion);
    return p;
}

std::shared_ptr<aspl::Driver> CreateDriver()
{
    auto context = std::make_shared<aspl::Context>();
    auto clock = std::make_shared<const SharedClock>();
    auto ring = std::make_shared<Ring>();

    aspl::DeviceParameters micParams = CommonDeviceParameters();
    micParams.Name = ferryxmic::MicName;
    micParams.DeviceUID = ferryxmic::MicUID;
    micParams.CanBeDefault = true;
    micParams.CanBeDefaultForSystemSounds = false;
    auto mic = std::make_shared<FerryxDevice>(context, micParams, clock, false);
    mic->AddStreamAsync(MonoFloatStream(aspl::Direction::Input));
    mic->SetIOHandler(std::make_shared<MicHandler>(ring));

    aspl::DeviceParameters writerParams = CommonDeviceParameters();
    writerParams.Name = ferryxmic::WriterName;
    writerParams.DeviceUID = ferryxmic::WriterUID;
    writerParams.CanBeDefault = false;
    writerParams.CanBeDefaultForSystemSounds = false;
    auto writer = std::make_shared<FerryxDevice>(context, writerParams, clock, true);
    writer->AddStreamAsync(MonoFloatStream(aspl::Direction::Output));
    writer->SetIOHandler(std::make_shared<WriterHandler>(ring));

    auto plugin = std::make_shared<aspl::Plugin>(context);
    plugin->AddDevice(mic);
    plugin->AddDevice(writer);

    return std::make_shared<aspl::Driver>(context, plugin);
}

} // namespace

extern "C" void* FerryxMicEntryPoint(CFAllocatorRef, CFUUIDRef typeUUID)
{
    if (!CFEqual(typeUUID, kAudioServerPlugInTypeUUID)) {
        return nullptr;
    }

    static std::shared_ptr<aspl::Driver> driver = CreateDriver();

    return driver->GetReference();
}
