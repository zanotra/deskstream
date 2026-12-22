#include <CoreVideo/CoreVideo.h>
#include <limits.h>
#include <stdint.h>
#include <x264.h>

static void set_rate(x264_param_t *p, int kbps) {
    p->rc.i_bitrate = kbps;
    p->rc.i_vbv_max_bitrate = kbps;
    // Allow eight frames of bitrate for bursts such as a detailed desktop IDR.
    p->rc.i_vbv_buffer_size = (kbps * 8 + (int)p->i_fps_num - 1) / (int)p->i_fps_num;
}

// Keep the versioned x264 structs on the C side. Each call returns one access unit.
x264_t *deskstream_x264_open(int width, int height, int fps, int kbps, int threads) {
    x264_param_t p;
    if (x264_param_default_preset(&p, "ultrafast", "zerolatency") < 0)
        return NULL;
    p.i_csp = X264_CSP_NV12;
    p.i_width = width;
    p.i_height = height;
    p.i_fps_num = fps;
    p.i_fps_den = 1;
    p.i_threads = threads;
    p.b_sliced_threads = 1;
    p.i_keyint_max = X264_KEYINT_MAX_INFINITE;
    p.b_repeat_headers = 1;
    p.b_annexb = 1;
    // The capture uses the BT.709 matrix and video range for this path.
    p.vui.i_colmatrix = 1;
    p.vui.b_fullrange = 0;
    p.rc.i_rc_method = X264_RC_ABR;
    set_rate(&p, kbps);
    p.i_log_level = X264_LOG_ERROR;
    if (x264_param_apply_profile(&p, "high") < 0)
        return NULL;
    return x264_encoder_open(&p);
}

int deskstream_x264_set_bitrate(x264_t *encoder, int kbps) {
    x264_param_t p;
    x264_encoder_parameters(encoder, &p);
    set_rate(&p, kbps);
    return x264_encoder_reconfig(encoder, &p);
}

int deskstream_x264_encode(x264_t *encoder, CVPixelBufferRef buffer, int64_t pts,
                           int force_idr, const uint8_t **data, int *keyframe) {
    x264_picture_t in, out;
    x264_picture_init(&in);
    in.i_pts = pts;
    in.i_type = force_idr ? X264_TYPE_IDR : X264_TYPE_AUTO;
    in.img.i_csp = X264_CSP_NV12;
    in.img.i_plane = 2;
    if (CVPixelBufferGetPlaneCount(buffer) != 2)
        return -2;
    CVReturn status = CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    if (status != kCVReturnSuccess)
        return status;

    int bytes = -3;
    for (int i = 0; i < 2; i++) {
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, i);
        in.img.plane[i] = CVPixelBufferGetBaseAddressOfPlane(buffer, i);
        if (!in.img.plane[i] || stride > INT_MAX)
            goto unlock;
        in.img.i_stride[i] = (int)stride;
    }

    x264_nal_t *nals;
    int count;
    bytes = x264_encoder_encode(encoder, &nals, &count, &in, &out);
    if (bytes > 0) {
        // x264 guarantees contiguous payloads until the next encode or close.
        *data = nals[0].p_payload;
        *keyframe = out.b_keyframe;
    }
unlock:
    status = CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    return status == kCVReturnSuccess ? bytes : status;
}
