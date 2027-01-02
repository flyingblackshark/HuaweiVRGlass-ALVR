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

// Intel Arc Battlemage (BMG-G21, including Arc B580 / B570 and Arc Pro B60 / B50) PCI Device IDs
// fall in the inclusive range 0xE200..0xE22F.
constexpr uint32_t INTEL_ARC_BMG_DEVICE_ID_MIN = 0xE200;
constexpr uint32_t INTEL_ARC_BMG_DEVICE_ID_MAX = 0xE22F;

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

constexpr bool IsIntelArcBattlemage(uint32_t vendorId, uint32_t deviceId) {
    return vendorId == PCI_VENDOR_ID_INTEL && deviceId >= INTEL_ARC_BMG_DEVICE_ID_MIN
        && deviceId <= INTEL_ARC_BMG_DEVICE_ID_MAX;
}

static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE200));
static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE20B));
static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE20C));
static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE211));
static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE212));
static_assert(IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE22F));
static_assert(!IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE1FF));
static_assert(!IsIntelArcBattlemage(PCI_VENDOR_ID_INTEL, 0xE230));
static_assert(!IsIntelArcBattlemage(PCI_VENDOR_ID_AMD, 0xE20B));
static_assert(!IsIntelArcBattlemage(PCI_VENDOR_ID_NVIDIA, 0xE20B));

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
