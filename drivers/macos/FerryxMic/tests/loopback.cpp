#include "FerryxMicConfig.hpp"

#include <CoreAudio/CoreAudio.h>
#include <dispatch/dispatch.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <csignal>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

namespace {

constexpr double ToneHz = 1000.0;
constexpr double ProbeHz = 1500.0;
constexpr float ToneAmplitude = 0.5f;
constexpr uint32_t RecordFrames = ferryxmic::SampleRate * 3 / 2;
constexpr uint32_t SettleFrames = ferryxmic::SampleRate / 4;

AudioObjectPropertyAddress Global(AudioObjectPropertySelector selector)
{
    return {selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
}

AudioObjectID DeviceForUID(const char* uid)
{
    CFStringRef cfuid = CFStringCreateWithCString(nullptr, uid, kCFStringEncodingUTF8);
    AudioObjectID device = kAudioObjectUnknown;
    UInt32 size = sizeof(device);
    const auto address = Global(kAudioHardwarePropertyTranslateUIDToDevice);
    const OSStatus status =
        AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(cfuid), &cfuid, &size, &device);
    CFRelease(cfuid);
    return status == noErr ? device : kAudioObjectUnknown;
}

bool InDeviceList(AudioObjectID device)
{
    const auto address = Global(kAudioHardwarePropertyDevices);
    UInt32 bytes = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &address, 0, nullptr, &bytes) != noErr) {
        return false;
    }
    std::vector<AudioObjectID> ids(bytes / sizeof(AudioObjectID));
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, nullptr, &bytes, ids.data()) != noErr) {
        return false;
    }
    for (AudioObjectID id : ids) {
        if (id == device) {
            return true;
        }
    }
    return false;
}

UInt32 ReadUInt32(AudioObjectID device, AudioObjectPropertySelector selector)
{
    UInt32 value = 0;
    UInt32 size = sizeof(value);
    const auto address = Global(selector);
    AudioObjectGetPropertyData(device, &address, 0, nullptr, &size, &value);
    return value;
}

long DriverVersion(AudioObjectID device)
{
    CFPropertyListRef value = nullptr;
    UInt32 size = sizeof(value);
    const auto address = Global(ferryxmic::VersionProperty);
    if (AudioObjectGetPropertyData(device, &address, 0, nullptr, &size, &value) != noErr || value == nullptr) {
        return -1;
    }
    SInt32 version = -1;
    if (CFGetTypeID(value) == CFNumberGetTypeID()) {
        CFNumberGetValue(static_cast<CFNumberRef>(value), kCFNumberSInt32Type, &version);
    }
    CFRelease(value);
    return version;
}

void SetBufferFrames(AudioObjectID device, UInt32 frames)
{
    const auto address = Global(kAudioDevicePropertyBufferFrameSize);
    AudioObjectSetPropertyData(device, &address, 0, nullptr, sizeof(frames), &frames);
}

struct Devices
{
    AudioObjectID mic = kAudioObjectUnknown;
    AudioObjectID writer = kAudioObjectUnknown;
};

bool Probe(Devices& devices, std::string& json)
{
    devices.mic = DeviceForUID(ferryxmic::MicUID);
    devices.writer = DeviceForUID(ferryxmic::WriterUID);
    const bool micOk = devices.mic != kAudioObjectUnknown;
    const bool writerOk = devices.writer != kAudioObjectUnknown;
    const bool micListed = micOk && InDeviceList(devices.mic);
    const bool writerListed = writerOk && InDeviceList(devices.writer);
    const UInt32 writerHidden = writerOk ? ReadUInt32(devices.writer, kAudioDevicePropertyIsHidden) : 0;
    const long micVersion = micOk ? DriverVersion(devices.mic) : -1;
    const long writerVersion = writerOk ? DriverVersion(devices.writer) : -1;
    char buf[512];
    std::snprintf(buf, sizeof(buf),
        "\"mic_resolved\":%s,\"mic_listed\":%s,\"writer_resolved\":%s,\"writer_listed\":%s,"
        "\"writer_hidden\":%u,\"mic_version\":%ld,\"writer_version\":%ld",
        micOk ? "true" : "false", micListed ? "true" : "false", writerOk ? "true" : "false",
        writerListed ? "true" : "false", unsigned(writerHidden), micVersion, writerVersion);
    json = buf;
    return micOk && micListed && writerOk && !writerListed && writerHidden == 1 &&
           micVersion == long(ferryxmic::DriverVersion) && writerVersion == long(ferryxmic::DriverVersion);
}

struct ToneState
{
    double phase = 0.0;
};

OSStatus WriteTone(AudioObjectID, const AudioTimeStamp*, const AudioBufferList*, const AudioTimeStamp*,
    AudioBufferList* output, const AudioTimeStamp*, void* context)
{
    auto* tone = static_cast<ToneState*>(context);
    const double step = 2.0 * M_PI * ToneHz / ferryxmic::SampleRate;
    double phase = tone->phase;
    for (UInt32 b = 0; b < output->mNumberBuffers; b++) {
        AudioBuffer& buffer = output->mBuffers[b];
        const UInt32 channels = buffer.mNumberChannels ? buffer.mNumberChannels : 1;
        const UInt32 frames = buffer.mDataByteSize / sizeof(float) / channels;
        auto* samples = static_cast<float*>(buffer.mData);
        phase = tone->phase;
        for (UInt32 f = 0; f < frames; f++) {
            const float v = ToneAmplitude * float(std::sin(phase));
            for (UInt32 c = 0; c < channels; c++) {
                samples[f * channels + c] = v;
            }
            phase += step;
        }
    }
    tone->phase = std::fmod(phase, 2.0 * M_PI);
    return noErr;
}

struct Recording
{
    std::vector<float> samples = std::vector<float>(RecordFrames);
    std::atomic<uint32_t> filled{0};
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
};

OSStatus Record(AudioObjectID, const AudioTimeStamp*, const AudioBufferList* input, const AudioTimeStamp*,
    AudioBufferList*, const AudioTimeStamp*, void* context)
{
    auto* rec = static_cast<Recording*>(context);
    uint32_t filled = rec->filled.load(std::memory_order_relaxed);
    if (filled >= RecordFrames || input->mNumberBuffers == 0) {
        return noErr;
    }
    const AudioBuffer& buffer = input->mBuffers[0];
    const UInt32 channels = buffer.mNumberChannels ? buffer.mNumberChannels : 1;
    const UInt32 frames = buffer.mDataByteSize / sizeof(float) / channels;
    const auto* samples = static_cast<const float*>(buffer.mData);
    for (UInt32 f = 0; f < frames && filled < RecordFrames; f++) {
        rec->samples[filled++] = samples[f * channels];
    }
    rec->filled.store(filled, std::memory_order_relaxed);
    if (filled >= RecordFrames) {
        dispatch_semaphore_signal(rec->done);
    }
    return noErr;
}

double GoertzelAmplitude(const float* x, size_t n, double hz)
{
    const double w = 2.0 * M_PI * hz / ferryxmic::SampleRate;
    const double coeff = 2.0 * std::cos(w);
    double s1 = 0.0;
    double s2 = 0.0;
    for (size_t i = 0; i < n; i++) {
        const double s0 = x[i] + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    const double power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    return 2.0 * std::sqrt(std::max(power, 0.0)) / double(n);
}

double Dbfs(double peak)
{
    return peak > 0.0 ? 20.0 * std::log10(peak) : -200.0;
}

int RunLoopback(const Devices& devices, const std::string& probeJson)
{
    SetBufferFrames(devices.writer, ferryxmic::IOBufferFrames);
    SetBufferFrames(devices.mic, ferryxmic::IOBufferFrames);

    ToneState tone;
    Recording rec;
    AudioDeviceIOProcID writeProc = nullptr;
    AudioDeviceIOProcID readProc = nullptr;
    if (AudioDeviceCreateIOProcID(devices.writer, WriteTone, &tone, &writeProc) != noErr ||
        AudioDeviceCreateIOProcID(devices.mic, Record, &rec, &readProc) != noErr) {
        std::printf("{%s,\"error\":\"create_ioproc\"}\n", probeJson.c_str());
        return 2;
    }
    const OSStatus startWriter = AudioDeviceStart(devices.writer, writeProc);
    const OSStatus startMic = AudioDeviceStart(devices.mic, readProc);
    const bool started = startWriter == noErr && startMic == noErr;
    const bool finished = started &&
        dispatch_semaphore_wait(rec.done, dispatch_time(DISPATCH_TIME_NOW, 5 * int64_t(NSEC_PER_SEC))) == 0;
    AudioDeviceStop(devices.mic, readProc);
    AudioDeviceStop(devices.writer, writeProc);
    AudioDeviceDestroyIOProcID(devices.mic, readProc);
    AudioDeviceDestroyIOProcID(devices.writer, writeProc);
    if (!finished) {
        std::printf("{%s,\"error\":\"record_timeout\",\"start_writer\":%d,\"start_mic\":%d,\"frames\":%u}\n",
            probeJson.c_str(), int(startWriter), int(startMic), rec.filled.load());
        return 2;
    }

    const float* x = rec.samples.data() + SettleFrames;
    const size_t n = RecordFrames - SettleFrames;
    double sumSquares = 0.0;
    for (size_t i = 0; i < n; i++) {
        sumSquares += double(x[i]) * x[i];
    }
    const double totalRms = std::sqrt(sumSquares / double(n));
    const double toneDb = Dbfs(GoertzelAmplitude(x, n, ToneHz));
    const double probeDb = Dbfs(GoertzelAmplitude(x, n, ProbeHz));
    const double expectedDb = Dbfs(ToneAmplitude);
    const bool pass = toneDb > expectedDb - 6.0 && toneDb - probeDb > 40.0;
    std::printf("{%s,\"frames\":%u,\"total_rms_dbfs\":%.2f,\"tone_1khz_dbfs\":%.2f,\"probe_1500hz_dbfs\":%.2f,"
                "\"expected_dbfs\":%.2f,\"pass\":%s}\n",
        probeJson.c_str(), RecordFrames, Dbfs(totalRms * std::sqrt(2.0)), toneDb, probeDb, expectedDb, pass ? "true" : "false");
    return pass ? 0 : 1;
}

OSStatus Discard(AudioObjectID, const AudioTimeStamp*, const AudioBufferList*, const AudioTimeStamp*,
    AudioBufferList*, const AudioTimeStamp*, void* context)
{
    static_cast<std::atomic<uint64_t>*>(context)->fetch_add(1, std::memory_order_relaxed);
    return noErr;
}

int RunHold(const Devices& devices)
{
    std::atomic<uint64_t> cycles{0};
    AudioDeviceIOProcID proc = nullptr;
    if (AudioDeviceCreateIOProcID(devices.mic, Discard, &cycles, &proc) != noErr ||
        AudioDeviceStart(devices.mic, proc) != noErr) {
        std::printf("{\"hold\":\"start_failed\"}\n");
        return 2;
    }
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGTERM);
    sigaddset(&set, SIGINT);
    pthread_sigmask(SIG_BLOCK, &set, nullptr);
    std::printf("HOLDING\n");
    std::fflush(stdout);
    int sig = 0;
    sigwait(&set, &sig);
    const OSStatus stop = AudioDeviceStop(devices.mic, proc);
    const OSStatus destroy = AudioDeviceDestroyIOProcID(devices.mic, proc);
    std::printf("{\"hold\":\"released\",\"signal\":%d,\"io_cycles\":%llu,\"stop_status\":%d,\"destroy_status\":%d}\n",
        sig, static_cast<unsigned long long>(cycles.load()), int(stop), int(destroy));
    return 0;
}

} // namespace

int main(int argc, char** argv)
{
    const std::string mode = argc > 1 ? argv[1] : "--loopback";
    Devices devices;
    std::string probeJson;
    const bool ok = Probe(devices, probeJson);
    if (mode == "--probe") {
        std::printf("{%s,\"installed\":%s}\n", probeJson.c_str(), ok ? "true" : "false");
        return ok ? 0 : 1;
    }
    if (!ok) {
        std::printf("{%s,\"error\":\"devices\"}\n", probeJson.c_str());
        return 2;
    }
    if (mode == "--hold") {
        return RunHold(devices);
    }
    if (mode == "--loopback") {
        return RunLoopback(devices, probeJson);
    }
    std::fprintf(stderr, "usage: %s [--loopback|--probe|--hold]\n", argv[0]);
    return 2;
}
