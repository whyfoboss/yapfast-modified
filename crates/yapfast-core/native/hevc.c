/* Decoding H265 someone streams through Go Live, with FFmpeg's HEVC decoder
 * from vendor/ffmpeg-src: libwebrtc's FFmpeg, which decode.c uses for H264,
 * has none. The same interface as decode.c: whole access units in, I420
 * planes out, valid until the next call on the decoder. */
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "libavcodec/avcodec.h"

extern void yapfast_hwenc_init_logging(void);

/* The widest or tallest picture a stream may send, as in decode.c. */
enum { MAX_SIDE = 8192 };

struct yapfast_hevc {
  AVCodecContext *context;
  AVPacket *packet;
  AVFrame *frame;
  unsigned char *padded;
  size_t padded_size;
  unsigned char *conv;
  size_t conv_size;
};

struct yapfast_picture {
  int width;
  int height;
  const unsigned char *y;
  const unsigned char *u;
  const unsigned char *v;
  int y_stride;
  int u_stride;
  int v_stride;
};

void yapfast_hevc_free(struct yapfast_hevc *decoder) {
  if (!decoder) return;
  avcodec_free_context(&decoder->context);
  av_packet_free(&decoder->packet);
  av_frame_free(&decoder->frame);
  free(decoder->padded);
  free(decoder->conv);
  free(decoder);
}

struct yapfast_hevc *yapfast_hevc_new_ex(unsigned threads, int frame_threading) {
  struct yapfast_hevc *decoder = calloc(1, sizeof *decoder);
  if (!decoder) return NULL;
  yapfast_hwenc_init_logging();
  const AVCodec *hevc = avcodec_find_decoder(AV_CODEC_ID_HEVC);
  decoder->context = hevc ? avcodec_alloc_context3(hevc) : NULL;
  decoder->packet = av_packet_alloc();
  decoder->frame = av_frame_alloc();
  if (!decoder->context || !decoder->packet || !decoder->frame) {
    yapfast_hevc_free(decoder);
    return NULL;
  }
  int use_frame = frame_threading && threads > 1;
  decoder->context->thread_count = (int)threads;
  decoder->context->thread_type =
      use_frame ? (FF_THREAD_FRAME | FF_THREAD_SLICE) : FF_THREAD_SLICE;
  decoder->context->max_pixels = (int64_t)MAX_SIDE * MAX_SIDE;
  /* Keep decoding complete pictures whose references went missing on RTP via
   * nearby_reference while soft PLI fetches a clean IDR, instead of stalling.
   * Leave AV_CODEC_FLAG_LOW_DELAY unset when requesting FF_THREAD_FRAME because
   * FFmpeg's validate_thread_parameters() otherwise silently drops frame
   * threading back to single-core slice threading. */
  decoder->context->flags |= AV_CODEC_FLAG_OUTPUT_CORRUPT;
  if (!use_frame) {
    decoder->context->flags |= AV_CODEC_FLAG_LOW_DELAY;
  }
  if (avcodec_open2(decoder->context, hevc, NULL) < 0) {
    yapfast_hevc_free(decoder);
    return NULL;
  }
  return decoder;
}

int yapfast_hevc_is_frame_threaded(const struct yapfast_hevc *decoder) {
  if (!decoder || !decoder->context) return 0;
  return (decoder->context->active_thread_type & FF_THREAD_FRAME) != 0;
}

struct yapfast_hevc *yapfast_hevc_new(unsigned threads) {
  return yapfast_hevc_new_ex(threads, 0);
}

void yapfast_hevc_flush(struct yapfast_hevc *decoder) {
  if (!decoder || !decoder->context) return;
  av_frame_unref(decoder->frame);
  avcodec_flush_buffers(decoder->context);
}

static unsigned char *ensure_conv(struct yapfast_hevc *decoder, size_t needed) {
  if (decoder->conv_size < needed) {
    unsigned char *grown = realloc(decoder->conv, needed);
    if (!grown) return NULL;
    decoder->conv = grown;
    decoder->conv_size = needed;
  }
  return decoder->conv;
}

/* Exports decoder->frame into picture. Returns 1 for a clean picture, 2 for a
 * continuity-recovered picture (missing reference substituted while PLI is in
 * flight), -4 for bitstream/slice corruption, -2 for unsupported pixel format
 * or dimensions, and -3 on allocation failure. */
// Validate cropped planes against their actual owning allocation, not
// linesize * height (the last row need not have any trailing padding).
static int covers(const AVFrame *frame, int plane, int rows, int cols) {
  AVBufferRef *buf = av_frame_get_plane_buffer(frame, plane);
  if (!buf || frame->linesize[plane] < cols) return 0;
  uintptr_t offset = (uintptr_t)frame->data[plane] - (uintptr_t)buf->data;
  if (offset > buf->size || (size_t)cols > buf->size - offset) return 0;
  return (size_t)(rows - 1) <= (buf->size - offset - (size_t)cols) / (size_t)frame->linesize[plane];
}

AVFrame *yapfast_hevc_direct_frame(struct yapfast_hevc *decoder) {
  AVFrame *f = decoder->frame;
  return f && (f->format == AV_PIX_FMT_YUV420P || f->format == AV_PIX_FMT_YUVJ420P) ? f : NULL;
}

static int export_hevc_frame(struct yapfast_hevc *decoder, struct yapfast_picture *picture) {
  AVFrame *frame = decoder->frame;
  if (frame->decode_error_flags &
      (FF_DECODE_ERROR_INVALID_BITSTREAM | FF_DECODE_ERROR_CONCEALMENT_ACTIVE |
       FF_DECODE_ERROR_DECODE_SLICES)) {
    av_frame_unref(decoder->frame);
    return -4;
  }
  int recovered = (frame->flags & AV_FRAME_FLAG_CORRUPT) != 0 ||
                  (frame->decode_error_flags & FF_DECODE_ERROR_MISSING_REFERENCE) != 0;
  if (frame->width <= 0 || frame->height <= 0 || frame->width > MAX_SIDE ||
      frame->height > MAX_SIDE) {
    av_frame_unref(decoder->frame);
    return -2;
  }
  int w = frame->width;
  int h = frame->height;
  int cw = (w + 1) / 2;
  int ch = (h + 1) / 2;
  if (frame->format == AV_PIX_FMT_YUV420P || frame->format == AV_PIX_FMT_YUVJ420P) {
    if (!frame->data[0] || !frame->data[1] || !frame->data[2] ||
        !covers(frame, 0, h, w) || !covers(frame, 1, ch, cw) || !covers(frame, 2, ch, cw)) {
      av_frame_unref(decoder->frame);
      return -2;
    }
    picture->width = w;
    picture->height = h;
    picture->y = frame->data[0];
    picture->u = frame->data[1];
    picture->v = frame->data[2];
    picture->y_stride = frame->linesize[0];
    picture->u_stride = frame->linesize[1];
    picture->v_stride = frame->linesize[2];
    return recovered ? 2 : 1;
  }
  if (frame->format == AV_PIX_FMT_NV12) {
    if (!frame->data[0] || !frame->data[1] ||
        !covers(frame, 0, h, w) || !covers(frame, 1, ch, cw * 2)) {
      av_frame_unref(decoder->frame);
      return -2;
    }
    size_t chroma = (size_t)cw * (size_t)ch;
    unsigned char *buf = ensure_conv(decoder, chroma * 2);
    if (!buf) return -3;
    unsigned char *dst_u = buf;
    unsigned char *dst_v = buf + chroma;
    for (int row = 0; row < ch; ++row) {
      const unsigned char *src = frame->data[1] + (size_t)row * (size_t)frame->linesize[1];
      unsigned char *u_row = dst_u + (size_t)row * (size_t)cw;
      unsigned char *v_row = dst_v + (size_t)row * (size_t)cw;
      for (int col = 0; col < cw; ++col) {
        u_row[col] = src[col * 2];
        v_row[col] = src[col * 2 + 1];
      }
    }
    picture->width = w;
    picture->height = h;
    picture->y = frame->data[0];
    picture->u = dst_u;
    picture->v = dst_v;
    picture->y_stride = frame->linesize[0];
    picture->u_stride = cw;
    picture->v_stride = cw;
    return recovered ? 2 : 1;
  }
  if (frame->format == AV_PIX_FMT_YUV420P10LE) {
    if (!frame->data[0] || !frame->data[1] || !frame->data[2] ||
        !covers(frame, 0, h, w * 2) || !covers(frame, 1, ch, cw * 2) || !covers(frame, 2, ch, cw * 2)) {
      av_frame_unref(decoder->frame);
      return -2;
    }
    size_t luma = (size_t)w * (size_t)h;
    size_t chroma = (size_t)cw * (size_t)ch;
    unsigned char *buf = ensure_conv(decoder, luma + chroma * 2);
    if (!buf) return -3;
    unsigned char *dst_y = buf;
    unsigned char *dst_u = dst_y + luma;
    unsigned char *dst_v = dst_u + chroma;
    for (int row = 0; row < h; ++row) {
      const unsigned char *src = frame->data[0] + (size_t)row * (size_t)frame->linesize[0];
      unsigned char *dst = dst_y + (size_t)row * (size_t)w;
      for (int col = 0; col < w; ++col) {
        uint16_t sample = (uint16_t)src[col * 2] | ((uint16_t)src[col * 2 + 1] << 8);
        dst[col] = (unsigned char)(sample >> 2);
      }
    }
    for (int row = 0; row < ch; ++row) {
      const unsigned char *su = frame->data[1] + (size_t)row * (size_t)frame->linesize[1];
      const unsigned char *sv = frame->data[2] + (size_t)row * (size_t)frame->linesize[2];
      unsigned char *du = dst_u + (size_t)row * (size_t)cw;
      unsigned char *dv = dst_v + (size_t)row * (size_t)cw;
      for (int col = 0; col < cw; ++col) {
        uint16_t u10 = (uint16_t)su[col * 2] | ((uint16_t)su[col * 2 + 1] << 8);
        uint16_t v10 = (uint16_t)sv[col * 2] | ((uint16_t)sv[col * 2 + 1] << 8);
        du[col] = (unsigned char)(u10 >> 2);
        dv[col] = (unsigned char)(v10 >> 2);
      }
    }
    picture->width = w;
    picture->height = h;
    picture->y = dst_y;
    picture->u = dst_u;
    picture->v = dst_v;
    picture->y_stride = w;
    picture->u_stride = cw;
    picture->v_stride = cw;
    return recovered ? 2 : 1;
  }
  av_frame_unref(decoder->frame);
  return -2;
}

/* Receives the next decoded picture queued in FFmpeg without discarding any
 * subsequent frames. When `synchronous` is non-zero, drains an in-flight
 * frame-threaded picture immediately without flushing DPB references. */
int yapfast_hevc_receive(struct yapfast_hevc *decoder, struct yapfast_picture *picture,
                         int synchronous) {
  if (!decoder || !decoder->context || !picture) return -1;
  av_frame_unref(decoder->frame);
  unsigned flags = synchronous ? AV_CODEC_RECEIVE_FRAME_FLAG_SYNCHRONOUS : 0u;
  int received = avcodec_receive_frame_flags(decoder->context, decoder->frame, flags);
  if (received == AVERROR(EAGAIN) || received == AVERROR_EOF) return 0;
  if (received < 0) {
    av_frame_unref(decoder->frame);
    return -1;
  }
  return export_hevc_frame(decoder, picture);
}

/* Decodes one access unit and returns at most one picture so queued frames are
 * never discarded; callers drain any additional frames with yapfast_hevc_receive. */
int yapfast_hevc_decode(struct yapfast_hevc *decoder, const unsigned char *data, size_t size,
                        struct yapfast_picture *picture) {
  if (!decoder || !decoder->context || !data || !size || !picture) return -1;
  if (size > INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE) return -1;
  /* The previous picture is valid only until this call. Return its buffer
   * to the decoder before it draws another one. */
  av_frame_unref(decoder->frame);
  /* FFmpeg's bitstream readers may read a little past the end. */
  size_t needed = size + AV_INPUT_BUFFER_PADDING_SIZE;
  if (decoder->padded_size < needed) {
    unsigned char *grown = realloc(decoder->padded, needed);
    if (!grown) return -3;
    decoder->padded = grown;
    decoder->padded_size = needed;
  }
  memcpy(decoder->padded, data, size);
  memset(decoder->padded + size, 0, AV_INPUT_BUFFER_PADDING_SIZE);
  decoder->packet->data = decoder->padded;
  decoder->packet->size = (int)size;
  int got = 0;
  int sent = avcodec_send_packet(decoder->context, decoder->packet);
  if (sent == AVERROR(EAGAIN)) {
    int received = avcodec_receive_frame(decoder->context, decoder->frame);
    if (received == 0) {
      got = 1;
    } else if (received != AVERROR(EAGAIN) && received != AVERROR_EOF) {
      av_frame_unref(decoder->frame);
      return -1;
    }
    sent = avcodec_send_packet(decoder->context, decoder->packet);
  }
  if (sent < 0 && sent != AVERROR(EAGAIN)) {
    if (!got) {
      av_frame_unref(decoder->frame);
      return -1;
    }
  }
  if (!got) {
    int received = avcodec_receive_frame(decoder->context, decoder->frame);
    if (received == AVERROR(EAGAIN) || received == AVERROR_EOF) {
      return (sent == AVERROR(EAGAIN)) ? -1 : 0;
    }
    if (received < 0) {
      av_frame_unref(decoder->frame);
      return -1;
    }
  }
  int res = export_hevc_frame(decoder, picture);
  /* Return 3 (clean) / 4 (recovered) whenever the new input packet was not
   * accepted (either EAGAIN or a send error after draining a prior frame) so
   * the caller publishes the drained frame without pushing rejected metadata
   * and retries the input packet cleanly. */
  if (sent < 0) {
    if (res == 1) return 3;
    if (res == 2) return 4;
  }
  return res;
}
