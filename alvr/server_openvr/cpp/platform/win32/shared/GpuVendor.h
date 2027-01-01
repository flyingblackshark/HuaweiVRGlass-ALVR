#pragma once

#include <array>
#include <cstddef>
#include <cstdint>

enum class GpuVendor {
    Unknown,
    AMD,
    NVIDIA,
    Intel,
};

enum class Win32EncoderBackend {
    AMF,
    NVENC,
    Intel,
};

constexpr uint32_t PCI_VENDOR_ID_AMD = 0x1002;
constexpr uint32_t PCI_VENDOR_ID_NVIDIA = 0x10DE;
constexpr uint32_t PCI_VENDOR_ID_INTEL = 0x8086;

// Intel Arc Battlemage (BMG-G21, including Arc B580 / B570) PCI Device IDs fall in 0xE20x.
constexpr uint32_t INTEL_ARC_BMG_DEVICE_ID_MASK = 0xFFF0;
constexpr uint32_t INTEL_ARC_BMG_DEVICE_ID_PREFIX = 0xE200;

// Intel integrated GPUs typically report 128 MiB of DedicatedVideoMemory in DXGI,
// whereas discrete Intel Arc GPUs report >= 1 GiB.
constexpr size_t INTEL_DISCRETE_MIN_VRAM_BYTES = 1024ULL * 1024ULL * 1024ULL;

inline GpuVendor ClassifyGpuVendor(uint32_t vendorId) {
    switch (vendorId) {
    case PCI_VENDOR_ID_AMD:
        return GpuVendor::AMD;
    case PCI_VENDOR_ID_NVIDIA:
        return GpuVendor::NVIDIA;
    case PCI_VENDOR_ID_INTEL:
        return GpuVendor::Intel;
    default:
        return GpuVendor::Unknown;
    }
}

inline const char* GpuVendorName(GpuVendor vendor) {
    switch (vendor) {
    case GpuVendor::AMD:
        return "AMD";
    case GpuVendor::NVIDIA:
        return "NVIDIA";
    case GpuVendor::Intel:
        return "Intel";
    case GpuVendor::Unknown:
    default:
        return "Unknown";
    }
}

inline bool IsIntelArcBattlemage(uint32_t vendorId, uint32_t deviceId) {
    return vendorId == PCI_VENDOR_ID_INTEL
        && (deviceId & INTEL_ARC_BMG_DEVICE_ID_MASK) == INTEL_ARC_BMG_DEVICE_ID_PREFIX;
}

inline bool IsDiscreteIntelGpu(
    uint32_t vendorId, uint32_t deviceId, size_t dedicatedVideoMemory
) {
    if (vendorId != PCI_VENDOR_ID_INTEL) {
        return false;
    }
    return IsIntelArcBattlemage(vendorId, deviceId)
        || dedicatedVideoMemory >= INTEL_DISCRETE_MIN_VRAM_BYTES;
}

inline bool IsIntelIntegratedGpu(
    uint32_t vendorId, uint32_t deviceId, size_t dedicatedVideoMemory
) {
    return vendorId == PCI_VENDOR_ID_INTEL
        && !IsDiscreteIntelGpu(vendorId, deviceId, dedicatedVideoMemory);
}

inline std::array<Win32EncoderBackend, 3> GetEncoderProbeOrder(GpuVendor vendor) {
    switch (vendor) {
    case GpuVendor::NVIDIA:
        return { Win32EncoderBackend::NVENC, Win32EncoderBackend::AMF, Win32EncoderBackend::Intel };
    case GpuVendor::Intel:
        return { Win32EncoderBackend::Intel, Win32EncoderBackend::AMF, Win32EncoderBackend::NVENC };
    case GpuVendor::AMD:
    case GpuVendor::Unknown:
    default:
        return { Win32EncoderBackend::AMF, Win32EncoderBackend::NVENC, Win32EncoderBackend::Intel };
    }
}
