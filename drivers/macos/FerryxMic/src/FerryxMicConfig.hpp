#pragma once

#include <CoreAudio/AudioHardware.h>
#include <cstdint>

namespace ferryxmic {

// Bumped whenever the HAL-visible contract (UIDs, format, property layout) changes.
// The host compares it with the version it bundles to report NeedsUpdate.
constexpr uint32_t DriverVersion = 1;

constexpr const char* MicName = "Ferryx Microphone";
constexpr const char* MicUID = "dev.ferryx.mic";
constexpr const char* WriterName = "Ferryx Microphone Writer";
constexpr const char* WriterUID = "dev.ferryx.mic.writer";
constexpr const char* ModelUID = "dev.ferryx.mic.model";

// 'fxvr': CFNumber (SInt32) holding DriverVersion, on both devices.
constexpr AudioObjectPropertySelector VersionProperty = 'fxvr';

constexpr uint32_t SampleRate = 48000;
constexpr uint32_t RingFrames = SampleRate / 10;
constexpr uint32_t IOBufferFrames = 240;

} // namespace ferryxmic
