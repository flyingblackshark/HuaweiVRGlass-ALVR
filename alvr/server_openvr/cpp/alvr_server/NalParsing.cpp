
#include "Logger.h"
#include "Utils.h"
#include "bindings.h"
#include <atomic>
#include <mutex>
#include <string.h>

static const char NAL_PREFIX_3B[] = { 0x00, 0x00, 0x01 };
static const char NAL_PREFIX_4B[] = { 0x00, 0x00, 0x00, 0x01 };

static const unsigned char H264_NAL_TYPE_SEI = 6;
static const unsigned char H264_NAL_TYPE_SPS = 7;
static const unsigned char HEVC_NAL_TYPE_VPS = 32;

static const unsigned char H264_NAL_TYPE_AUD = 9;
static const unsigned char HEVC_NAL_TYPE_AUD = 35;
static const unsigned char HEVC_NAL_TYPE_PREFIX_SEI = 39;
static const unsigned char HEVC_NAL_TYPE_SUFFIX_SEI = 40;

static std::atomic<bool> g_av1GotFrame { false };

void ResetNalParsingState() { g_av1GotFrame.store(false); }

int8_t getNalPrefixSize(const unsigned char* buf, int len) {
    if (len >= (int)sizeof(NAL_PREFIX_3B)
        && memcmp(buf, NAL_PREFIX_3B, sizeof(NAL_PREFIX_3B)) == 0) {
        return sizeof(NAL_PREFIX_3B);
    } else if (len >= (int)sizeof(NAL_PREFIX_4B)
               && memcmp(buf, NAL_PREFIX_4B, sizeof(NAL_PREFIX_4B)) == 0) {
        return sizeof(NAL_PREFIX_4B);
    } else {
        return -1;
    }
}

int findNextNalOffset(const unsigned char* buf, int len, int startOffset) {
    for (int offset = startOffset; offset < len; offset++) {
        if (getNalPrefixSize(buf + offset, len - offset) >= 0) {
            return offset;
        }
    }
    return -1;
}

/*
Sends the (VPS + )SPS + PPS video configuration headers from H.264 or H.265 stream as a sequence of
NALs. (VPS + )SPS + PPS have short size (8bytes + 28bytes in some environment), so we can assume
SPS + PPS is contained in first fragment.
*/
void sendHeaders(int codec, unsigned char*& buf, int& len, int nalNum) {
    unsigned char* cursor = buf;
    int headersLen = 0;
    int foundHeaders = -1; // Offset by 1 header to find the length until the next header

    while (headersLen < len) {
        int8_t prefixSize = getNalPrefixSize(cursor, len - headersLen);
        if (prefixSize < 0) {
            cursor++;
            headersLen++;
            continue;
        }
        foundHeaders++;
        if (foundHeaders == nalNum) {
            break;
        }
        headersLen += prefixSize;
        cursor += prefixSize;
    }

    if (foundHeaders != nalNum) {
        return;
    }

    SetVideoConfigNals((const unsigned char*)buf, headersLen, codec);

    // move the cursor forward excluding config NALs
    buf = cursor;
    len -= headersLen;
}

void processH264Nals(unsigned char*& buf, int& len) {
    unsigned char* cursor = buf;
    int remaining = len;

    while (remaining > 0) {
        int8_t prefixSize = getNalPrefixSize(cursor, remaining);
        if (prefixSize < 0 || prefixSize + 1 > remaining) {
            return;
        }

        unsigned char nalType = cursor[prefixSize] & 0x1F;
        if (nalType == H264_NAL_TYPE_AUD || nalType == H264_NAL_TYPE_SEI) {
            int nextOffset = findNextNalOffset(cursor, remaining, prefixSize + 1);
            if (nextOffset < 0) {
                return;
            }
            cursor += nextOffset;
            remaining -= nextOffset;
            continue;
        }

        if (nalType == H264_NAL_TYPE_SPS) {
            buf = cursor;
            len = remaining;
            sendHeaders(ALVR_CODEC_H264, buf, len, 2); // 2 headers SPS and PPS
        }
        return;
    }
}

void processHevcNals(unsigned char*& buf, int& len) {
    unsigned char* cursor = buf;
    int remaining = len;

    while (remaining > 0) {
        int8_t prefixSize = getNalPrefixSize(cursor, remaining);
        if (prefixSize < 0 || prefixSize + 2 > remaining) {
            return;
        }

        unsigned char nalType = (cursor[prefixSize] >> 1) & 0x3F;
        if (nalType == HEVC_NAL_TYPE_AUD || nalType == HEVC_NAL_TYPE_PREFIX_SEI
            || nalType == HEVC_NAL_TYPE_SUFFIX_SEI) {
            int nextOffset = findNextNalOffset(cursor, remaining, prefixSize + 2);
            if (nextOffset < 0) {
                return;
            }
            cursor += nextOffset;
            remaining -= nextOffset;
            continue;
        }

        if (nalType == HEVC_NAL_TYPE_VPS) {
            buf = cursor;
            len = remaining;
            sendHeaders(ALVR_CODEC_HEVC, buf, len, 3); // 3 headers VPS, SPS and PPS
        }
        return;
    }
}

void ParseFrameNals(
    int codec, unsigned char* buf, int len, unsigned long long targetTimestampNs, bool isIdr
) {
    if (len < (int)sizeof(NAL_PREFIX_4B)) {
        return;
    }

    if (codec == ALVR_CODEC_H264) {
        processH264Nals(buf, len);
    } else if (codec == ALVR_CODEC_HEVC) {
        processHevcNals(buf, len);
    } else if (codec == ALVR_CODEC_AV1 && !g_av1GotFrame.exchange(true)) {
        SetVideoConfigNals(0, 0, codec);
    }

    VideoSend(targetTimestampNs, buf, len, isIdr);
}
