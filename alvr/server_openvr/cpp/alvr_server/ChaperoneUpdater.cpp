#include "ALVR-common/packet_types.h"
#include "Logger.h"
#include "bindings.h"
#include <cmath>
#include <memory>
#include <mutex>

#ifndef __APPLE__
// Workaround symbol clash in openvr.h / openvr_driver.h
namespace alvr_chaperone {
#include <openvr.h>
}
using namespace alvr_chaperone;
#endif

std::mutex chaperone_mutex;

bool isOpenvrInit = false;

void InitOpenvrClient() {
    Debug("InitOpenvrClient");

#ifndef __APPLE__
    std::unique_lock<std::mutex> lock(chaperone_mutex);

    if (isOpenvrInit) {
        return;
    }

    vr::EVRInitError error;
    // Background needed for VRCompositor()->GetTrackingSpace()
    vr::VR_Init(&error, vr::VRApplication_Background);

    if (error != vr::VRInitError_None) {
        Warn("Failed to init OpenVR client! Error: %d", error);
        return;
    }
    isOpenvrInit = true;
#endif
}

void ShutdownOpenvrClient() {
    Debug("ShutdownOpenvrClient");

#ifndef __APPLE__
    std::unique_lock<std::mutex> lock(chaperone_mutex);

    if (!isOpenvrInit) {
        return;
    }

    isOpenvrInit = false;
    vr::VR_Shutdown();
#endif
}

bool IsOpenvrClientReady() { return isOpenvrInit; }

void _SetChaperoneArea(float areaWidth, float areaHeight) {
    Debug("SetChaperoneArea");

#ifndef __APPLE__
    if (!std::isfinite(areaWidth) || !std::isfinite(areaHeight) || areaWidth <= 0.0f
        || areaHeight <= 0.0f) {
        Warn(
            "Skipping SetChaperoneArea due to invalid dimensions: width=%f, height=%f",
            areaWidth,
            areaHeight
        );
        return;
    }

    std::unique_lock<std::mutex> lock(chaperone_mutex);

    if (!isOpenvrInit) {
        Warn("Skipping SetChaperoneArea because OpenVR client is not initialized");
        return;
    }

    const vr::HmdMatrix34_t MATRIX_IDENTITY
        = { { { 1.0, 0.0, 0.0, 0.0 }, { 0.0, 1.0, 0.0, 0.0 }, { 0.0, 0.0, 1.0, 0.0 } } };

    const float halfWidth = areaWidth * 0.5f;
    const float halfHeight = areaHeight * 0.5f;

    float perimeterPoints[4][2];

    perimeterPoints[0][0] = -halfWidth;
    perimeterPoints[0][1] = -halfHeight;
    perimeterPoints[1][0] = -halfWidth;
    perimeterPoints[1][1] = halfHeight;
    perimeterPoints[2][0] = halfWidth;
    perimeterPoints[2][1] = halfHeight;
    perimeterPoints[3][0] = halfWidth;
    perimeterPoints[3][1] = -halfHeight;

    auto setup = vr::VRChaperoneSetup();

    if (setup != nullptr) {
        setup->SetWorkingPerimeter(reinterpret_cast<vr::HmdVector2_t*>(perimeterPoints), 4);
        setup->SetWorkingStandingZeroPoseToRawTrackingPose(&MATRIX_IDENTITY);
        setup->SetWorkingSeatedZeroPoseToRawTrackingPose(&MATRIX_IDENTITY);
        setup->SetWorkingPlayAreaSize(areaWidth, areaHeight);
        setup->CommitWorkingCopy(vr::EChaperoneConfigFile_Live);
    }

    auto settings = vr::VRSettings();

    if (settings != nullptr) {
        // Hide SteamVR Chaperone
        settings->SetFloat(
            vr::k_pch_CollisionBounds_Section, vr::k_pch_CollisionBounds_FadeDistance_Float, 0.0f
        );
    }

#endif
}

#ifdef __linux__
std::unique_ptr<vr::HmdMatrix34_t> GetInvZeroPose() {
    Debug("GetInvZeroPose");

    std::unique_lock<std::mutex> lock(chaperone_mutex);
    if (!isOpenvrInit) {
        return nullptr;
    }
    auto mat = std::make_unique<vr::HmdMatrix34_t>();
    // revert pulls live into working copy
    vr::VRChaperoneSetup()->RevertWorkingCopy();
    auto compositor = vr::VRCompositor();
    if (compositor == nullptr) {
        return nullptr;
    }
    if (compositor->GetTrackingSpace() == vr::TrackingUniverseStanding) {
        vr::VRChaperoneSetup()->GetWorkingStandingZeroPoseToRawTrackingPose(mat.get());
    } else {
        vr::VRChaperoneSetup()->GetWorkingSeatedZeroPoseToRawTrackingPose(mat.get());
    }
    return mat;
}
#endif
