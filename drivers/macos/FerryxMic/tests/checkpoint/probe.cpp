// Resolves a device UID and reports whether it is hidden and absent from the device list.
#include <CoreAudio/CoreAudio.h>
#include <cstdio>
#include <vector>

int main(int argc, char** argv)
{
    const char* uid = argc > 1 ? argv[1] : "dev.ferryx.checkpoint.hidden";
    CFStringRef cfuid = CFStringCreateWithCString(nullptr, uid, kCFStringEncodingUTF8);
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 size = sizeof(dev);
    AudioObjectPropertyAddress tr = {kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    OSStatus st = AudioObjectGetPropertyData(kAudioObjectSystemObject, &tr, sizeof(cfuid), &cfuid, &size, &dev);
    UInt32 hidden = 0;
    if (st == noErr && dev != kAudioObjectUnknown) {
        AudioObjectPropertyAddress h = {kAudioDevicePropertyIsHidden, kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain};
        size = sizeof(hidden);
        AudioObjectGetPropertyData(dev, &h, 0, nullptr, &size, &hidden);
    }
    AudioObjectPropertyAddress all = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain};
    UInt32 bytes = 0;
    AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &all, 0, nullptr, &bytes);
    std::vector<AudioObjectID> ids(bytes / sizeof(AudioObjectID));
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &all, 0, nullptr, &bytes, ids.data());
    bool listed = false;
    for (AudioObjectID id : ids) {
        listed = listed || (id == dev && dev != kAudioObjectUnknown);
    }
    std::printf("{\"uid\":\"%s\",\"status\":%d,\"device_id\":%u,\"resolved\":%s,\"is_hidden\":%u,"
                "\"in_device_list\":%s,\"device_count\":%zu}\n",
        uid, int(st), unsigned(dev), (st == noErr && dev != kAudioObjectUnknown) ? "true" : "false",
        unsigned(hidden), listed ? "true" : "false", ids.size());
    return (st == noErr && dev != kAudioObjectUnknown && hidden == 1 && !listed) ? 0 : 1;
}
