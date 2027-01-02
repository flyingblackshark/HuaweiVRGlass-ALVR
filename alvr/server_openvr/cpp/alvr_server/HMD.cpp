#include "HMD.h"

#include "Controller.h"
#include "Logger.h"
#include "Paths.h"
#include "PoseHistory.h"
#include "Utils.h"
#include "ViveTrackerProxy.h"
#include "bindings.h"

#ifdef _WIN32
#include "platform/win32/CEncoder.h"
#elif __APPLE__
#include "platform/macos/CEncoder.h"
#else
#include "platform/linux/CEncoder.h"
#endif

Hmd::Hmd()
    : TrackedDevice(
          HEAD_ID,
          Settings_Instance()->m_trackingRefOnly ? vr::TrackedDeviceClass_TrackingReference
                                                 : vr::TrackedDeviceClass_HMD
      )
    , m_baseComponentsInitialized(false)
    , m_streamComponentsInitialized(false) {
    Debug("Hmd::constructor");

    auto dummy_fov = FfiFov { -1.0, 1.0, 1.0, -1.0 };
    auto dummy_pose = FfiPose { { 0, 0, 0, 1 }, { 0, 0, 0 } };
    auto dummy_m_viewParams = FfiViewParams { dummy_pose, dummy_fov };

    this->m_viewParams[0] = dummy_m_viewParams;
    this->m_viewParams[1] = dummy_m_viewParams;

    m_poseHistory = std::make_shared<PoseHistory>();

    if (Settings_Instance()->m_enableViveTrackerProxy) {
        m_viveTrackerProxy = std::make_unique<ViveTrackerProxy>(*this);
        if (!vr::VRServerDriverHost()->TrackedDeviceAdded(
                m_viveTrackerProxy->GetSerialNumber(),
                vr::TrackedDeviceClass_GenericTracker,
                m_viveTrackerProxy.get()
            )) {
            Warn("Failed to register Vive tracker");
        }
    }
}

Hmd::~Hmd() {
    Debug("Hmd::destructor");

    if (m_encoder) {
        Debug("Hmd::~Hmd(): Stopping encoder...\n");
        m_encoder->Stop();
        m_encoder.reset();
    }

#ifdef _WIN32
    if (m_D3DRender) {
        m_D3DRender->Shutdown();
        m_D3DRender.reset();
    }
#endif
}

bool Hmd::activate() {
    Debug("Hmd::Activate");

    auto vr_properties = vr::VRProperties();

    SetOpenvrProps((void*)this, this->device_id);

    vr_properties->SetFloatProperty(
        this->prop_container,
        vr::Prop_DisplayFrequency_Float,
        static_cast<float>(Settings_Instance()->m_refreshRate)
    );

    vr::VRDriverInput()->CreateBooleanComponent(this->prop_container, "/proximity", &m_proximity);

#ifdef _WIN32
    float originalIPD
        = vr::VRSettings()->GetFloat(vr::k_pch_SteamVR_Section, vr::k_pch_SteamVR_IPD_Float);
    vr::VRSettings()->SetFloat(vr::k_pch_SteamVR_Section, vr::k_pch_SteamVR_IPD_Float, 0.063);
#endif

    HmdMatrix_SetIdentity(&m_eyeToHeadLeft);
    HmdMatrix_SetIdentity(&m_eyeToHeadRight);

// Disable async reprojection on Linux. Windows interface uses IVRDriverDirectModeComponent
// which never applies reprojection
// Also Disable async reprojection on vulkan
#ifndef _WIN32
    vr::VRSettings()->SetBool(
        vr::k_pch_SteamVR_Section,
        vr::k_pch_SteamVR_EnableLinuxVulkanAsync_Bool,
        Settings_Instance()->m_enableLinuxVulkanAsyncCompute
    );
    vr::VRSettings()->SetBool(
        vr::k_pch_SteamVR_Section,
        vr::k_pch_SteamVR_DisableAsyncReprojection_Bool,
        !Settings_Instance()->m_enableLinuxAsyncReprojection
    );
#endif

    if (!m_baseComponentsInitialized) {
        m_baseComponentsInitialized = true;

        if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
            m_D3DRender = std::make_shared<CD3DRender>();

            // Use the same adapter as vrcompositor uses. If another adapter is used, vrcompositor
            // When m_nAdapterIndex < 0 (default), CD3DRender selects the high-performance GPU via
            // DXGI 1.6 (falling back to adapter index 0 if unavailable). Setting m_nAdapterIndex >=
            // 0 forces a specific DXGI adapter index to align with SteamVR vrcompositor in direct
            // mode if shared texture opening fails on a multi-GPU system.
            if (!m_D3DRender->Initialize(Settings_Instance()->m_nAdapterIndex)) {
                Error(
                    "Could not create graphics device for adapter_index=%d. If you configured a "
                    "manual adapter_index, verify it matches an available GPU or set it to -1 "
                    "(automatic) or 0.\n",
                    Settings_Instance()->m_nAdapterIndex
                );
                return false;
            }

            CD3DRender::AdapterInfo adapterInfo;
            if (!m_D3DRender->GetAdapterInfo(adapterInfo)) {
                Error("Failed to get primary adapter info!\n");
                return false;
            }
            m_adapterName = adapterInfo.description;

            auto vendor = ClassifyGpuVendor(adapterInfo.vendorId);
            const char* intelClass = "";
            if (vendor == GpuVendor::Intel) {
                if (IsIntelArcBattlemage(adapterInfo.vendorId, adapterInfo.deviceId)) {
                    intelClass = " [Discrete Intel Arc Battlemage]";
                } else if (IsDiscreteIntelGpu(
                               adapterInfo.vendorId,
                               adapterInfo.deviceId,
                               adapterInfo.dedicatedVideoMemory
                           )) {
                    intelClass = " [Discrete Intel GPU]";
                } else {
                    intelClass = " [Integrated Intel GPU]";
                }
            }

            const uint64_t adapterLuid = CD3DRender::PackAdapterLuid(adapterInfo.adapterLuid);

            Info(
                "Using adapter #%d: %ls (Vendor: %s 0x%04X, DeviceId: 0x%04X, LUID: 0x%016llX, "
                "DedicatedVRAM: %llu MiB, Mode: %s)%s\n",
                adapterInfo.adapterIndex,
                m_adapterName.c_str(),
                GpuVendorName(vendor),
                adapterInfo.vendorId,
                adapterInfo.deviceId,
                static_cast<unsigned long long>(adapterLuid),
                static_cast<unsigned long long>(adapterInfo.dedicatedVideoMemory / (1024 * 1024)),
                Settings_Instance()->m_nAdapterIndex < 0 ? "auto-high-performance" : "manual",
                intelClass
            );

            if (adapterInfo.adapterLuid.LowPart == 0 && adapterInfo.adapterLuid.HighPart == 0) {
                Warn("Skipping Prop_GraphicsAdapterLuid_Uint64 publication because active adapter "
                     "LUID is zero.\n");
            } else {
                vr::ETrackedPropertyError existingLuidError = vr::TrackedProp_Success;
                const uint64_t existingLuid = vr_properties->GetUint64Property(
                    this->prop_container, vr::Prop_GraphicsAdapterLuid_Uint64, &existingLuidError
                );
                if (existingLuidError == vr::TrackedProp_Success) {
                    Info(
                        "Preserving existing Prop_GraphicsAdapterLuid_Uint64 override: 0x%016llX "
                        "(active adapter LUID: 0x%016llX)\n",
                        static_cast<unsigned long long>(existingLuid),
                        static_cast<unsigned long long>(adapterLuid)
                    );
                } else {
                    const vr::ETrackedPropertyError setLuidError = vr_properties->SetUint64Property(
                        this->prop_container, vr::Prop_GraphicsAdapterLuid_Uint64, adapterLuid
                    );
                    if (setLuidError != vr::TrackedProp_Success) {
                        const char* errorName = vr::VRPropertiesRaw()
                            ? vr::VRPropertiesRaw()->GetPropErrorNameFromEnum(setLuidError)
                            : "UnknownError";
                        Warn(
                            "Failed to set Prop_GraphicsAdapterLuid_Uint64 (0x%016llX): %s\n",
                            static_cast<unsigned long long>(adapterLuid),
                            errorName
                        );
                    } else {
                        Info(
                            "Published Prop_GraphicsAdapterLuid_Uint64: 0x%016llX\n",
                            static_cast<unsigned long long>(adapterLuid)
                        );
                    }
                }
            }

            Info("OSVer: %ls\n", GetWindowsOSVersion().c_str());

            m_directModeComponent
                = std::make_shared<OvrDirectModeComponent>(m_D3DRender, m_poseHistory);
#endif
        }

        DriverReadyIdle(this->device_class == vr::TrackedDeviceClass_HMD);
    }

    if (this->device_class == vr::TrackedDeviceClass_HMD) {
        vr::VREvent_Data_t eventData;
        eventData.ipd = { 0.063 };
        vr::VRServerDriverHost()->VendorSpecificEvent(
            this->object_id, vr::VREvent_IpdChanged, eventData, 0
        );
    }

    return true;
}

void* Hmd::get_component(const char* component_name_and_version) {
    Debug("Hmd::GetComponent %s", component_name_and_version);

    // NB: "this" pointer needs to be statically cast to point to the correct vtable

    auto name_and_vers = std::string(component_name_and_version);
    if (name_and_vers == vr::IVRDisplayComponent_Version) {
        return (vr::IVRDisplayComponent*)this;
    }

#ifdef _WIN32
    if (name_and_vers == vr::IVRDriverDirectModeComponent_Version) {
        return m_directModeComponent.get();
    }
#endif

    return nullptr;
}

void Hmd::OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion) {
    Debug("Hmd::OnPoseUpdated");

    if (this->object_id == vr::k_unTrackedDeviceIndexInvalid) {
        return;
    }
    auto pose = vr::DriverPose_t {};
    pose.poseIsValid = true;
    pose.result = vr::TrackingResult_Running_OK;
    pose.deviceIsConnected = true;

    pose.qWorldFromDriverRotation = HmdQuaternion_Init(1, 0, 0, 0);
    pose.qDriverFromHeadRotation = HmdQuaternion_Init(1, 0, 0, 0);

    pose.qRotation = HmdQuaternion_Init(
        motion.pose.orientation.w,
        motion.pose.orientation.x,
        motion.pose.orientation.y,
        motion.pose.orientation.z
    );

    pose.vecPosition[0] = motion.pose.position[0];
    pose.vecPosition[1] = motion.pose.position[1];
    pose.vecPosition[2] = motion.pose.position[2];

    this->submit_pose(pose);

    m_poseHistory->OnPoseUpdated(targetTimestampNs, motion);

    if (m_viveTrackerProxy)
        m_viveTrackerProxy->update();

#if !defined(_WIN32) && !defined(__APPLE__)
    // This has to be set after initialization is done, because something in vrcompositor is
    // setting it to 90Hz in the meantime
    if (!m_refreshRateSet && m_encoder && m_encoder->IsConnected()) {
        m_refreshRateSet = true;
        vr::VRProperties()->SetFloatProperty(
            this->prop_container,
            vr::Prop_DisplayFrequency_Float,
            static_cast<float>(Settings_Instance()->m_refreshRate)
        );
    }
#endif
}

void Hmd::StartStreaming() {
    Debug("Hmd::StartStreaming");

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, true, 0.0);

    if (m_streamComponentsInitialized) {
        if (m_encoder) {
            m_encoder->OnStreamStart();
        }
        return;
    }

    // Spin up a separate thread to handle the overlapped encoding/transmit step.
    if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
        m_encoder = std::make_shared<CEncoder>();
        try {
            m_encoder->Initialize(m_D3DRender);
        } catch (Exception e) {
            Error(
                "Your GPU (%ls) does not meet the requirements for video encoding. %s %s\n%s %s\n",
                m_adapterName.c_str(),
                "If you get this error after changing some settings, you can revert them by",
                "deleting the file \"session.json\" in the installation folder.",
                "Failed to initialize CEncoder:",
                e.what()
            );
            m_encoder.reset();
            return;
        }
        m_encoder->Start();

        m_directModeComponent->SetEncoder(m_encoder);

#elif __APPLE__
        m_encoder = std::make_shared<CEncoder>();
#else
        m_encoder = std::make_shared<CEncoder>(m_poseHistory);
        m_encoder->Start();
#endif
        m_encoder->OnStreamStart();
    }

    m_streamComponentsInitialized = true;
}

void Hmd::StopStreaming() {
    Debug("Hmd::StopStreaming");

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, false, 0.0);
}

void Hmd::SetViewParams(const FfiViewParams params[2]) {
    Debug("Hmd::SetViewParams");

    this->m_viewParams[0] = params[0];
    this->m_viewParams[1] = params[1];

    // The OpenXR spec defines the HMD position as the midpoint
    // between the eyes, so conversion to this is handled by the
    // client.
    auto left_transform = pose_to_mat(params[0].pose);
    auto right_transform = pose_to_mat(params[1].pose);
    vr::VRServerDriverHost()->SetDisplayEyeToHead(object_id, left_transform, right_transform);

    auto left_proj = fov_to_tangents(params[0].fov);
    auto right_proj = fov_to_tangents(params[1].fov);
    vr::VRServerDriverHost()->SetDisplayProjectionRaw(object_id, left_proj, right_proj);

#ifdef _WIN32
    if (m_encoder) {
        m_encoder->SetViewParams(left_proj, left_transform, right_proj, right_transform);
    }
#endif

    // todo: check if this is still needed
    vr::VRServerDriverHost()->VendorSpecificEvent(
        object_id, vr::VREvent_LensDistortionChanged, {}, 0
    );
}

void Hmd::SetProximityState(bool headsetIsWorn) {
    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, headsetIsWorn, 0.0);
}

void Hmd::GetWindowBounds(int32_t* pnX, int32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight) {
    Debug(
        "Hmd::GetWindowBounds %dx%d - %dx%d\n",
        0,
        0,
        Settings_Instance()->m_renderWidth,
        Settings_Instance()->m_renderHeight
    );

    *pnX = 0;
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth;
    *pnHeight = Settings_Instance()->m_renderHeight;
}

bool Hmd::IsDisplayRealDisplay() {
#ifdef _WIN32
    return false;
#else
    return true;
#endif
}

void Hmd::GetRecommendedRenderTargetSize(uint32_t* pnWidth, uint32_t* pnHeight) {
    *pnWidth = Settings_Instance()->m_recommendedTargetWidth / 2;
    *pnHeight = Settings_Instance()->m_recommendedTargetHeight;
    Debug("Hmd::GetRecommendedRenderTargetSize %dx%d\n", *pnWidth, *pnHeight);
}

void Hmd::GetEyeOutputViewport(
    vr::EVREye eEye, uint32_t* pnX, uint32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight
) {
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth / 2;
    *pnHeight = Settings_Instance()->m_renderHeight;

    if (eEye == vr::Eye_Left) {
        *pnX = 0;
    } else {
        *pnX = Settings_Instance()->m_renderWidth / 2;
    }

    Debug("Hmd::GetEyeOutputViewport Eye=%d %dx%d %dx%d\n", eEye, *pnX, *pnY, *pnWidth, *pnHeight);
}

void Hmd::GetProjectionRaw(vr::EVREye eye, float* left, float* right, float* top, float* bottom) {
    auto proj = fov_to_tangents(this->m_viewParams[eye].fov);
    *left = proj.vTopLeft.v[0];
    *right = proj.vBottomRight.v[0];
    *top = proj.vTopLeft.v[1];
    *bottom = proj.vBottomRight.v[1];

    Debug("Hmd::GetProjectionRaw Eye=%d %f %f %f %f\n", eye, *left, *right, *top, *bottom);
}

vr::DistortionCoordinates_t Hmd::ComputeDistortion(vr::EVREye, float u, float v) {
    return { { u, v }, { u, v }, { u, v } };
}

bool Hmd::ComputeInverseDistortion(
    vr::HmdVector2_t* pResult, vr::EVREye, uint32_t, float fU, float fV
) {
    pResult->v[0] = fU;
    pResult->v[1] = fV;
    return true;
}
