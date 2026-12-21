// Minimal plug-in for the hidden-UID checkpoint: one hidden output-only device.
#include <aspl/Driver.hpp>
#include <CoreAudio/AudioServerPlugIn.h>

namespace {
std::shared_ptr<aspl::Driver> Create()
{
    auto context = std::make_shared<aspl::Context>();
    aspl::DeviceParameters p;
    p.Name = "Ferryx Checkpoint Hidden Writer";
    p.Manufacturer = "Ferryx";
    p.DeviceUID = "dev.ferryx.checkpoint.hidden";
    p.ModelUID = "dev.ferryx.checkpoint";
    p.SampleRate = 48000;
    p.ChannelCount = 1;
    p.CanBeDefault = false;
    p.CanBeDefaultForSystemSounds = false;
    auto device = std::make_shared<aspl::Device>(context, p);
    aspl::StreamParameters sp;
    sp.Direction = aspl::Direction::Output;
    sp.Format.mSampleRate = 48000;
    sp.Format.mFormatID = kAudioFormatLinearPCM;
    sp.Format.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    sp.Format.mBitsPerChannel = 32;
    sp.Format.mChannelsPerFrame = 1;
    sp.Format.mBytesPerFrame = 4;
    sp.Format.mFramesPerPacket = 1;
    sp.Format.mBytesPerPacket = 4;
    device->AddStreamAsync(sp);
    device->SetIsHidden(true);
    auto plugin = std::make_shared<aspl::Plugin>(context);
    plugin->AddDevice(device);
    return std::make_shared<aspl::Driver>(context, plugin);
}
} // namespace

extern "C" void* FerryxCheckpointEntryPoint(CFAllocatorRef, CFUUIDRef typeUUID)
{
    if (!CFEqual(typeUUID, kAudioServerPlugInTypeUUID)) {
        return nullptr;
    }
    static std::shared_ptr<aspl::Driver> driver = Create();
    return driver->GetReference();
}
