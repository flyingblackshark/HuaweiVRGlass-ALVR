#include "PoseHistory.h"
#include "Utils.h"
#include "include/openvr_math.h"

#include <cassert>
#include <cmath>
#include <cstdint>
#include <iostream>
#include <limits>

void Debug(const char*, ...) { }

namespace {

FfiDeviceMotion MakeMotion(float w, float x, float y, float z) {
    FfiDeviceMotion motion {};
    motion.pose.orientation.w = w;
    motion.pose.orientation.x = x;
    motion.pose.orientation.y = y;
    motion.pose.orientation.z = z;
    return motion;
}

vr::HmdMatrix34_t RotationMatrixFromQuat(double w, double x, double y, double z) {
    vr::HmdMatrix34_t mat {};
    HmdMatrix_QuatToMat(w, x, y, z, &mat);
    return mat;
}

vr::HmdMatrix34_t RotationMatrixFromYaw(double yawRad) {
    vr::HmdQuaternion_t q = vrmath::quaternionFromRotationY(yawRad);
    return RotationMatrixFromQuat(q.w, q.x, q.y, q.z);
}

FfiDeviceMotion MakeYawMotion(double yawRad) {
    vr::HmdQuaternion_t q = vrmath::quaternionFromRotationY(yawRad);
    return MakeMotion(
        static_cast<float>(q.w),
        static_cast<float>(q.x),
        static_cast<float>(q.y),
        static_cast<float>(q.z)
    );
}

void TestEmptyBufferReturnsNullopt() {
    PoseHistory history;
    vr::HmdMatrix34_t query {};
    HmdMatrix_SetIdentity(&query);

    auto match = history.GetBestPoseMatch(query);
    assert(!match.has_value());
}

void TestNanInputReturnsNullopt() {
    PoseHistory history;
    history.OnPoseUpdated(100, MakeMotion(1.0f, 0.0f, 0.0f, 0.0f));

    vr::HmdMatrix34_t query {};
    HmdMatrix_SetIdentity(&query);
    query.m[0][0] = std::numeric_limits<float>::quiet_NaN();

    auto match = history.GetBestPoseMatch(query);
    assert(!match.has_value());
}

void TestIdenticalRotationsPreferNewest() {
    PoseHistory history;
    FfiDeviceMotion stationary = MakeYawMotion(0.35);
    vr::HmdMatrix34_t query = RotationMatrixFromQuat(
        stationary.pose.orientation.w,
        stationary.pose.orientation.x,
        stationary.pose.orientation.y,
        stationary.pose.orientation.z
    );

    history.OnPoseUpdated(1000, stationary);
    history.OnPoseUpdated(2000, stationary);
    history.OnPoseUpdated(3000, stationary);

    auto match = history.GetBestPoseMatch(query);
    assert(match.has_value());
    assert(match->targetTimestampNs == 3000);

    // Exceed the 360-frame cap with identical stationary poses
    for (uint64_t ts = 4000; ts <= 400000; ts += 1000) {
        history.OnPoseUpdated(ts, stationary);
    }

    auto latestMatch = history.GetBestPoseMatch(query);
    assert(latestMatch.has_value());
    assert(latestMatch->targetTimestampNs == 400000);
}

void TestEqualNonZeroDistanceTiePrefersNewest() {
    PoseHistory history;
    FfiDeviceMotion poseA = MakeYawMotion(0.0);
    FfiDeviceMotion poseB = MakeYawMotion(1.0);

    history.OnPoseUpdated(100, poseA);
    history.OnPoseUpdated(200, poseB);
    history.OnPoseUpdated(300, poseA);

    // Query slightly offset from poseA (non-zero distance, still much closer to poseA than poseB)
    vr::HmdMatrix34_t query = RotationMatrixFromYaw(0.05);

    auto match = history.GetBestPoseMatch(query);
    assert(match.has_value());
    assert(match->targetTimestampNs == 300);
}

void TestDistinctRotationsReturnClosestRegardlessOfAge() {
    PoseHistory history;
    history.OnPoseUpdated(100, MakeYawMotion(0.0));
    history.OnPoseUpdated(200, MakeYawMotion(0.5));
    history.OnPoseUpdated(300, MakeYawMotion(1.0));

    // Closest to oldest
    auto oldestMatch = history.GetBestPoseMatch(RotationMatrixFromYaw(0.02));
    assert(oldestMatch.has_value());
    assert(oldestMatch->targetTimestampNs == 100);

    // Closest to middle
    auto middleMatch = history.GetBestPoseMatch(RotationMatrixFromYaw(0.48));
    assert(middleMatch.has_value());
    assert(middleMatch->targetTimestampNs == 200);

    // Closest to newest
    auto newestMatch = history.GetBestPoseMatch(RotationMatrixFromYaw(1.03));
    assert(newestMatch.has_value());
    assert(newestMatch->targetTimestampNs == 300);
}

void TestNonIdentitySetTransform() {
    PoseHistory history;
    vr::HmdMatrix34_t transform = RotationMatrixFromYaw(0.75);
    history.SetTransform(transform);

    FfiDeviceMotion poseA = MakeYawMotion(0.25);
    FfiDeviceMotion poseB = MakeYawMotion(-0.4);

    history.OnPoseUpdated(1000, poseA);
    history.OnPoseUpdated(2000, poseB);
    history.OnPoseUpdated(3000, poseA);

    vr::HmdMatrix34_t rawPoseA = RotationMatrixFromQuat(
        poseA.pose.orientation.w,
        poseA.pose.orientation.x,
        poseA.pose.orientation.y,
        poseA.pose.orientation.z
    );
    vr::HmdMatrix34_t transformedPoseA = vrmath::matMul33(transform, rawPoseA);

    auto tieMatch = history.GetBestPoseMatch(transformedPoseA);
    assert(tieMatch.has_value());
    assert(tieMatch->targetTimestampNs == 3000);

    vr::HmdMatrix34_t rawPoseB = RotationMatrixFromQuat(
        poseB.pose.orientation.w,
        poseB.pose.orientation.x,
        poseB.pose.orientation.y,
        poseB.pose.orientation.z
    );
    vr::HmdMatrix34_t transformedPoseB = vrmath::matMul33(transform, rawPoseB);

    auto distinctMatch = history.GetBestPoseMatch(transformedPoseB);
    assert(distinctMatch.has_value());
    assert(distinctMatch->targetTimestampNs == 2000);
}

} // namespace

int main() {
    TestEmptyBufferReturnsNullopt();
    TestNanInputReturnsNullopt();
    TestIdenticalRotationsPreferNewest();
    TestEqualNonZeroDistanceTiePrefersNewest();
    TestDistinctRotationsReturnClosestRegardlessOfAge();
    TestNonIdentitySetTransform();

    std::cout << "All PoseHistory tests passed." << std::endl;
    return 0;
}
