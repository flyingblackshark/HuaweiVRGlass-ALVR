#include "VideoEncoder.h"

VideoColorSignalInfo VideoEncoder::GetColorSignalInfo(bool enableHdr, bool useFullRange) {
    VideoColorSignalInfo info {};
    info.videoFormat = 5; // Unspecified (ITU-T H.273 / mfxExtVideoSignalInfo)
    info.videoFullRange = useFullRange ? 1 : 0;
    info.colourDescriptionPresent = 1;
    if (enableHdr) {
        info.colourPrimaries = 9; // BT.2020
        info.transferCharacteristics = 13; // sRGB / IEC 61966-2-1
        info.matrixCoefficients = 9; // BT.2020 NCL
    } else {
        info.colourPrimaries = 1; // BT.709
        info.transferCharacteristics = 13; // sRGB / IEC 61966-2-1
        info.matrixCoefficients = 1; // BT.709
    }
    return info;
}
